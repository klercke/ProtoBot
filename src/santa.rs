use crate::{Context, Error};

use chrono::{prelude::*, Duration};
use poise::serenity_prelude::UserId;
use poise::serenity_prelude::{self as serenity, CreateScheduledEvent};
use regex::Regex;
use rusqlite::{self, OptionalExtension};
use std::fmt::Write;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

// Note: this file is sort of a mess.
// It will be cleaned up in #68 and #141

/// Longest budget text allowed, in characters.
const MAX_BUDGET_LEN: usize = 50;

/// Longest reminder window allowed, in hours (one week).
const MAX_REMINDER_HOURS: i64 = 168;

/// Represents a Secret Santa participant (SQLite table `santa_participants`)
#[derive(Debug)]
struct Participant {
    guild_id: String,
    user_id: String,
    registered_at: i64,
    steam: Option<String>,
}

/// Represents a Secret Santa assignment (SQLite table `santa_assignments`)
#[derive(Debug)]
struct Assignment {
    participant: i64,
    giftee: i64,
}

/// Represents a Secret Santa guild (SQLite table `santa_guilds`)
#[derive(Debug)]
#[expect(
    clippy::struct_field_names,
    reason = "Mirrors the santa_guilds.guild_id column. Will be renamed in #88"
)]
struct Guild {
    id: i64,
    guild_id: String,
    drawing_time: Option<i64>,
    gifting_time: Option<i64>,
    drawing_event_id: Option<u64>,
    gifting_event_id: Option<u64>,
    budget: Option<String>,
    rules_url: Option<String>,
    reminder_hours: i64,
    role_id: Option<u64>,
}

/// One Santa's assignment, ready to send as a DM
#[derive(Debug)]
struct AssignmentDm {
    giver_id: u64,
    giftee_id: u64,
    giftee_steam: String,
}

/// A guild whose automatic Secret Santa draw is due
#[derive(Debug, PartialEq, Eq)]
struct DueDraw {
    guild: String,
    channel: Option<u64>,
    role: Option<u64>,
}

/// A guild whose Secret Santa gift reminders are due
#[derive(Debug, PartialEq, Eq)]
struct DueReminder {
    guild_id: String,
    channel_id: Option<u64>,
    gift_at: i64,
    role_id: Option<u64>,
}

/// The giftee a Santa was assigned
#[derive(Debug, PartialEq, Eq)]
struct Giftee {
    user_id: String,
    steam: Option<String>,
}

/// Used to determine whether Secret Santa registrations can change in a server
#[derive(Debug, PartialEq, Eq)]
enum RegistrationState {
    NoEvent,
    Open,
    AlreadyDrawn,
    PastDeadline,
}

/// The two Discord events a Secret Santa can have
#[derive(Debug, Clone, Copy)]
enum SantaEvent {
    Drawing,
    Gifting,
}

impl SantaEvent {
    const fn name(self) -> &'static str {
        match self {
            Self::Drawing => "Secret Santa Drawing",
            Self::Gifting => "Secret Santa Gifting",
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Drawing => "This is the deadline to sign up for Secret Santa. Santas will be assigned at this time.",
            Self::Gifting => "This is the time you should schedule your Secret Santa gifts to be delivered.",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Drawing => "drawing",
            Self::Gifting => "gifting",
        }
    }
}

impl Participant {
    fn insert(db: &rusqlite::Connection, p: &Self) -> rusqlite::Result<i64> {
        db.execute(
            "INSERT INTO santa_participants (guild_id, user_id, registered_at, steam)
            VALUES (?1, ?2, ?3, ?4)",
            (&p.guild_id, &p.user_id, p.registered_at, &p.steam),
        )?;
        Ok(db.last_insert_rowid())
    }

    fn get(
        db: &rusqlite::Connection,
        guild_id: &str,
        user_id: &str,
    ) -> rusqlite::Result<Option<Self>> {
        let mut stmt = db.prepare(
            "SELECT id, guild_id, user_id, registered_at, steam
            FROM santa_participants
            WHERE guild_id = ?1 AND user_id = ?2",
        )?;

        let row = stmt.query_row([guild_id, user_id], |row| {
            Ok(Self {
                guild_id: row.get(1)?,
                user_id: row.get(2)?,
                registered_at: row.get(3)?,
                steam: row.get(4)?,
            })
        });

        match row {
            Ok(p) => Ok(Some(p)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Assignment {
    fn insert(db: &rusqlite::Connection, a: &Self) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO santa_assignments (participant_id, giftee_id)
            VALUES (?1, ?2)",
            (&a.participant, &a.giftee),
        )?;
        Ok(())
    }
}

impl Guild {
    fn get(db: &rusqlite::Connection, guild_id: &str) -> rusqlite::Result<Option<Self>> {
        let mut stmt = db.prepare(
            r"SELECT id, guild_id, draw_at, gift_at, drawing_event_id, gifting_event_id, budget, rules_url, reminder_hours, role_id
            FROM santa_guilds
            WHERE guild_id = ?1",
        )?;

        let row = stmt.query_row([guild_id], |row| {
            Ok(Self {
                id: row.get(0)?,
                guild_id: row.get(1)?,
                drawing_time: row.get(2)?,
                gifting_time: row.get(3)?,
                drawing_event_id: row.get(4)?,
                gifting_event_id: row.get(5)?,
                budget: row.get(6)?,
                rules_url: row.get(7)?,
                reminder_hours: row.get(8)?,
                role_id: row.get(9)?,
            })
        });

        match row {
            Ok(g) => Ok(Some(g)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn create(
        db: &rusqlite::Connection,
        guild_id: &str,
        draw_at: Option<i64>,
        gift_at: Option<i64>,
        draw_event_id: Option<u64>,
        gift_event_id: Option<u64>,
        announce_channel_id: Option<u64>,
    ) -> rusqlite::Result<i64> {
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "INSERT INTO santa_guilds (guild_id, draw_at, gift_at, created_at, drawing_event_id, gifting_event_id, announce_channel_id)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            (guild_id, draw_at, gift_at, now, draw_event_id, gift_event_id, announce_channel_id),
        )?;
        Ok(db.last_insert_rowid())
    }

    /// Saves the Discord event ID for one of a server's Secret Santa events.
    fn set_event_id(
        db: &rusqlite::Connection,
        guild_id: &str,
        event: SantaEvent,
        event_id: u64,
    ) -> rusqlite::Result<()> {
        let sql = match event {
            SantaEvent::Drawing => {
                "UPDATE santa_guilds SET drawing_event_id = ?1 WHERE guild_id = ?2"
            }
            SantaEvent::Gifting => {
                "UPDATE santa_guilds SET gifting_event_id = ?1 WHERE guild_id = ?2"
            }
        };
        db.execute(sql, (event_id, guild_id))?;
        Ok(())
    }

    /// Sets the budget and/or rules link for a server.
    /// A `None` value leaves that field unchanged.
    fn set_details(
        db: &rusqlite::Connection,
        guild_id: &str,
        budget: Option<&str>,
        rules_url: Option<&str>,
    ) -> rusqlite::Result<()> {
        db.execute(
            r"
            UPDATE santa_guilds
            SET budget = COALESCE(?2, budget),
                rules_url = COALESCE(?3, rules_url)
            WHERE guild_id = ?1",
            (guild_id, budget, rules_url),
        )?;

        Ok(())
    }

    /// Sets the ID of the role to be assigned to all Secret Santa participants in a server.
    fn set_role(db: &rusqlite::Connection, guild_id: &str, role_id: u64) -> rusqlite::Result<()> {
        db.execute(
            "UPDATE santa_guilds
            SET role_id = ?1
            WHERE guild_id = ?2",
            (&role_id, &guild_id),
        )?;

        Ok(())
    }

    /// Stops giving out a Secret Santa role in a server.
    fn clear_role(db: &rusqlite::Connection, guild_id: &str) -> rusqlite::Result<()> {
        db.execute(
            "UPDATE santa_guilds
            SET role_id = NULL
            WHERE guild_id = ?1",
            [guild_id],
        )?;

        Ok(())
    }
}

/// Checks a Secret Santa time before it's saved.
/// Returns a message for the user if it's out of range or already past.
fn validate_time(ts: i64, now: i64) -> Result<(), String> {
    if event_start(ts).is_err() {
        return Err("That timestamp is out of range. Use a Unix timestamp in seconds.".to_string());
    }
    if ts <= now {
        return Err(format!(
            "<t:{ts}:F> is in the past. Pick a time in the future."
        ));
    }
    Ok(())
}

/// Checks that gifts happen after the drawing.
/// Passes if either time isn't set.
fn validate_order(draw_at: Option<i64>, gift_at: Option<i64>) -> Result<(), String> {
    match (draw_at, gift_at) {
        (Some(draw), Some(gift)) if gift <= draw => {
            Err("The gifting time has to be after the drawing time.".to_string())
        }
        _ => Ok(()),
    }
}

/// Initialize a Secret Santa event in a server.
#[poise::command(
    slash_command,
    default_member_permissions = "MANAGE_EVENTS",
    required_bot_permissions = "MANAGE_EVENTS"
)]
#[expect(
    clippy::too_many_lines,
    reason = "This will be split up during the v0.13 module refactor"
)]
pub async fn santa_create(
    ctx: Context<'_>,
    #[description = "The time that you will assign Santas (Unix timestamp)"] draw_at: Option<i64>,
    #[description = "The time when gifts are to be sent (Unix timestamp)"] gift_at: Option<i64>,
    #[description = "The maximum budget or price range for your Secret Santa event"] budget: Option<
        String,
    >,
    #[description = "A link to the rules for your Secret Santa event. Tip: This can be a Discord Message Link"]
    rules_url: Option<String>,
) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        "Received request to create Secret Santa"
    );

    // Show bot as typing. Ignore any errors that come from this
    let typing = ctx.channel_id().broadcast_typing(&ctx).await;
    if let Err(e) = typing {
        warn!(?e, %guild_id, "Failed to start typing indicator for Secret Santa init");
    }

    // Validate details before sending messages
    if let Err(msg) = validate_details(budget.as_deref(), rules_url.as_deref()) {
        info!(%guild_id, user_id = %ctx.author().id, reason = %msg, "Rejected Secret Santa creation");
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Check times before creating anything
    let now = Utc::now().timestamp();
    for (event, time) in [
        (SantaEvent::Drawing, draw_at),
        (SantaEvent::Gifting, gift_at),
    ] {
        let Some(ts) = time else { continue };
        if let Err(msg) = validate_time(ts, now) {
            let msg = format!("Invalid {} time: {msg}", event.label());
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                event = %event.label(),
                timestamp = ts,
                reason = %msg,
                "Rejected Secret Santa creation"
            );
            reply_private(ctx, msg).await?;
            return Ok(());
        }
    }
    if let Err(msg) = validate_order(draw_at, gift_at) {
        info!(%guild_id, user_id = %ctx.author().id, draw_at, gift_at, "Rejected Secret Santa creation with gift time before draw time");
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Get a database handle and lock connection
    let db = ctx.data().db.clone();
    let db = db.lock().await;
    debug!("Acquired database lock for Secret Santa initialization");

    // Check if guild already exists in Santa database
    let guild_exists: Option<i64> = db
        .query_row(
            "SELECT id FROM santa_guilds WHERE guild_id = ?1",
            [&guild_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| {
            error!(?e, %guild_id, "Failed to query existing servers");
            e
        })?;

    // Skip doing anything if guild already exists
    if guild_exists.is_some() {
        let msg = "A Secret Santa event already exists for this server!";
        reply_private(ctx, msg).await?;
        info!(%guild_id, "Secret Santa already exists, ignoring request");
        return Ok(());
    }

    let response = "Initializing Secret Santa for this server...";
    ctx.say(response).await?;

    // Create guild in Santa database
    let _id = Guild::create(
        &db,
        &guild_id,
        draw_at,
        gift_at,
        None,
        None,
        Some(ctx.channel_id().get()),
    )
    .map_err(|e| {
        error!(?e, %guild_id, "Failed to create Secret Santa");
        e
    })?;
    info!(%guild_id, "Created Secret Santa database entry");

    // Set `budget` and `rules_url` if provided
    Guild::set_details(&db, &guild_id, budget.as_deref(), rules_url.as_deref())?;
    if budget.is_some() || rules_url.is_some() {
        info!(%guild_id, budget = budget.as_deref(), rules_url = rules_url.as_deref(), "Set Secret Santa details");
    }

    // Get HTTP to create events
    let http = ctx.serenity_context().http.clone();

    // Create the Discord events
    for (event, time) in [
        (SantaEvent::Drawing, draw_at),
        (SantaEvent::Gifting, gift_at),
    ] {
        let Some(ts) = time else { continue };
        match create_event(&http, discord_guild, event, ts).await {
            Ok(event_id) => {
                Guild::set_event_id(&db, &guild_id, event, event_id)?;
                info!(%guild_id, label = %event.label(), event_id, "Created Secret Santa event");
            }
            Err(e) => {
                error!(?e, %guild_id, label = %event.label(), "Failed to create Secret Santa event");
                ctx.say(format!(
                    "Failed to create Discord event for Secret Santa {}: {e}",
                    event.label()
                ))
                .await?;
            }
        }
    }

    debug!("Released database lock after Secret Santa initialization.");
    ctx.say("Secret Santa initialized for this server!").await?;
    info!(%guild_id, "Initialized Secret Santa");
    Ok(())
}

/// Sets the drawing time, gifting time and/or gift reminder for the Secret Santa.
#[expect(
    clippy::too_many_lines,
    reason = "This will be split up during the v0.13 module refactor"
)]
#[poise::command(
    slash_command,
    default_member_permissions = "MANAGE_EVENTS",
    required_bot_permissions = "MANAGE_EVENTS"
)]
pub async fn santa_set_time(
    ctx: Context<'_>,
    #[description = "Drawing time (Unix timestamp)"] draw_at: Option<i64>,
    #[description = "Gifting time (Unix timestamp)"] gift_at: Option<i64>,
    #[description = "Hours before gift time to remind Santas (0 turns reminders off)"]
    remind_hours: Option<i64>,
) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    info!(%guild_id, user_id = %ctx.author().id, "Requested Secret Santa time update");

    // Read the guild, then release the lock before any Discord requests
    let found = {
        let db = ctx.data().db.lock().await;
        Guild::get(&db, &guild_id)?
    };

    let Some(mut guild) = found else {
        info!(%guild_id, user_id = %ctx.author().id, "Tried to update Secret Santa times, but no event exists");
        let msg = "No Secret Santa event exists for this server! Run `/santa_create` first.";
        reply_private(ctx, msg).await?;
        return Ok(());
    };

    // Check times before changing anything.
    // 0 clears a time, so it's skipped.
    let now = Utc::now().timestamp();
    for (event, time) in [
        (SantaEvent::Drawing, draw_at),
        (SantaEvent::Gifting, gift_at),
    ] {
        let Some(ts) = time.filter(|&ts| ts != 0) else {
            continue;
        };
        if let Err(msg) = validate_time(ts, now) {
            let msg = format!("Invalid {} time: {msg}", event.label());
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                event = %event.label(),
                timestamp = ts,
                reason = %msg,
                "Rejected Secret Santa time"
            );
            reply_private(ctx, msg).await?;
            return Ok(());
        }
    }

    // Compare the times as they'll be after this update.
    // A new time wins over the saved one and 0 clears it.
    let new_draw = draw_at.map_or(guild.drawing_time, |ts| (ts != 0).then_some(ts));
    let new_gift = gift_at.map_or(guild.gifting_time, |ts| (ts != 0).then_some(ts));
    if let Err(msg) = validate_order(new_draw, new_gift) {
        info!(%guild_id, user_id = %ctx.author().id, draw_at = new_draw, gift_at = new_gift, "Rejected Secret Santa time with gift time before draw time");
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Check the reminder window before changing anything
    if let Some(hours) = remind_hours {
        if !(0..=MAX_REMINDER_HOURS).contains(&hours) {
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                remind_hours = hours,
                "Rejected Secret Santa reminder time"
            );
            let msg = format!("Reminder hours must be between 0 and {MAX_REMINDER_HOURS}.");
            reply_private(ctx, msg).await?;
            return Ok(());
        }
        guild.reminder_hours = hours;
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            remind_hours = hours,
            "Set Secret Santa reminder time"
        );
    }

    let http = ctx.serenity_context().http.clone();
    let mut notes: Vec<String> = Vec::new();

    ctx.defer().await?;

    // Update struct values and event times
    if let Some(ts) = draw_at {
        notes.extend(
            apply_time(
                &http,
                discord_guild,
                &mut guild.drawing_time,
                &mut guild.drawing_event_id,
                ts,
                SantaEvent::Drawing,
            )
            .await,
        );
        if ts == 0 {
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                "Cleared Secret Santa drawing time"
            );
        } else {
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                draw_at = ts,
                "Set Secret Santa drawing time"
            );
        }
    }
    if let Some(ts) = gift_at {
        notes.extend(
            apply_time(
                &http,
                discord_guild,
                &mut guild.gifting_time,
                &mut guild.gifting_event_id,
                ts,
                SantaEvent::Gifting,
            )
            .await,
        );
        if ts == 0 {
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                "Cleared Secret Santa gifting time"
            );
        } else {
            info!(
                %guild_id,
                user_id = %ctx.author().id,
                gift_at = ts,
                "Set Secret Santa gifting time"
            );
        }
    }

    // Write updated values to the DB.
    // Re-arm the automatic draw if the draw time changed.
    // Re-arm the reminder if the gift time or reminder window changed.
    // NOTE: This has a potential race condition if two admins run the command at the same time
    {
        let db = ctx.data().db.lock().await;
        db.execute(
            "UPDATE santa_guilds
            SET draw_at = ?1,
            gift_at = ?2,
            auto_draw_attempted_at = CASE WHEN ?4 THEN NULL ELSE auto_draw_attempted_at END,
            reminder_hours = ?5,
            reminder_sent_at = CASE WHEN ?6 THEN NULL ELSE reminder_sent_at END,
            drawing_event_id = ?7,
            gifting_event_id = ?8
            WHERE id = ?3",
            (
                &guild.drawing_time,
                &guild.gifting_time,
                &guild.id,
                draw_at.is_some(),
                guild.reminder_hours,
                gift_at.is_some() || remind_hours.is_some(),
                guild.drawing_event_id,
                guild.gifting_event_id,
            ),
        )?;
    }

    let draw_display = guild.drawing_time.map_or_else(
        || "Not set".to_string(),
        |ts| format!("<t:{ts}:F> (<t:{ts}:R>)"),
    );
    let gift_display = guild.gifting_time.map_or_else(
        || "Not set".to_string(),
        |ts| format!("<t:{ts}:F> (<t:{ts}:R>)"),
    );
    let reminder_display = match guild.reminder_hours {
        0 => "Off".to_string(),
        1 => "1 hour before gift time".to_string(),
        hours => format!("{hours} hours before gift time"),
    };

    let mut msg = format!(
        "Secret Santa times for this server:\n**Draw:** {draw_display}\n**Gift:** {gift_display}\n**Reminder:** {reminder_display}"
    );
    for note in notes {
        let _ = write!(msg, "\n-# {note}");
    }
    ctx.say(msg).await?;

    Ok(())
}

/// Updates the details (`budget` and `rules_url`) for an event.
#[poise::command(slash_command, default_member_permissions = "MANAGE_EVENTS")]
pub async fn santa_set_details(
    ctx: Context<'_>,
    #[description = "The maximum budget or price range for your Secret Santa event"] budget: Option<
        String,
    >,
    #[description = "A link to the rules for your Secret Santa event. Tip: This can be a Discord Message Link"]
    rules_url: Option<String>,
) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    info!(%guild_id, user_id = %ctx.author().id, "Requested Secret Santa details update");

    if let Err(msg) = validate_details(budget.as_deref(), rules_url.as_deref()) {
        info!(%guild_id, user_id = %ctx.author().id, reason = %msg, "Rejected Secret Santa details update");
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    let db = ctx.data().db.clone();
    let db = db.lock().await;

    let Some(guild) = Guild::get(&db, &guild_id)? else {
        info!(%guild_id, user_id = %ctx.author().id, "Tried to update Secret Santa details, but no event exists");
        let msg = "No Secret Santa event exists for this server! Run `/santa_create` first.";
        reply_private(ctx, msg).await?;
        return Ok(());
    };

    // Set `budget` and `rules_url` if provided
    Guild::set_details(&db, &guild_id, budget.as_deref(), rules_url.as_deref())?;

    // Log the update
    info!(
        %guild_id,
        user_id = %ctx.author().id,
        budget = budget.as_deref(),
        rules_url = rules_url.as_deref(),
        "Updated Secret Santa details"
    );

    // Inform the user of the successful update
    let budget_display = budget
        .or(guild.budget)
        .unwrap_or_else(|| "Not set".to_string());
    let rules_url_display = rules_url
        .or(guild.rules_url)
        .map_or_else(|| "Not set".to_string(), |url| format!("<{url}>"));
    let msg = format!(
        "Updated details for this server's Secret Santa:\n**Budget:** {budget_display}\n**Rules:** {rules_url_display}"
    );
    ctx.say(msg).await?;

    Ok(())
}

/// Checks a budget and rules link before they're saved.
/// Returns a message for the user if either one is invalid.
fn validate_details(budget: Option<&str>, rules_url: Option<&str>) -> Result<(), String> {
    if budget.is_some_and(|b| b.chars().count() > MAX_BUDGET_LEN) {
        return Err(format!(
            "The budget can be at most {MAX_BUDGET_LEN} characters long."
        ));
    }

    if rules_url.is_some_and(|url| !url.starts_with("https://")) {
        return Err("The rules link must start with `https://`.".to_string());
    }

    Ok(())
}

/// Sets or clears the time for one Secret Santa event and keeps its Discord event in sync.
/// Creates a new Discord event if there isn't one or if the old one can't be moved.
/// Returns a note to be presented to the user when their attention is needed.
async fn apply_time(
    http: &serenity::Http,
    guild: serenity::GuildId,
    time: &mut Option<i64>,
    event_id: &mut Option<u64>,
    ts: i64,
    event: SantaEvent,
) -> Option<String> {
    let label = event.label();

    if ts == 0 {
        *time = None;
        return event_id.map(|_| {
            format!(
                "The Discord {label} event has had its time removed, but the event was not deleted. Delete it by hand if you don't want it."
            )
        });
    }

    *time = Some(ts);

    // Move the existing event if there is one
    let mut note = None;
    if let Some(id) = *event_id {
        match move_event(http, guild, id, ts).await {
            Ok(()) => return None,
            Err(e) => {
                warn!(?e, guild_id = %guild, %label, event_id = id, "Failed to move Secret Santa event, creating a new one");
                note = Some(format!(
                    "The old Discord {label} event couldn't be moved, so I made a new one. You may want to delete the old one."
                ));
            }
        }
    }

    // There's no event, or the old one couldn't be moved
    match create_event(http, guild, event, ts).await {
        Ok(new_id) => {
            info!(guild_id = %guild, %label, event_id = new_id, "Created Secret Santa event");
            *event_id = Some(new_id);
            note
        }
        Err(e) => {
            warn!(?e, guild_id = %guild, %label, "Failed to create Secret Santa event");
            Some(format!("Couldn't create the Discord {label} event."))
        }
    }
}

/// Converts a Unix timestamp to an event start time.
/// Fails for a timestamp that chrono can't represent.
fn event_start(timestamp: i64) -> Result<DateTime<Utc>, Error> {
    Ok(Utc
        .timestamp_opt(timestamp, 0)
        .single()
        .ok_or("Invalid timestamp")?)
}

/// Creates a Discord scheduled event for a Secret Santa time and returns its ID.
async fn create_event(
    http: &serenity::Http,
    guild: serenity::GuildId,
    event: SantaEvent,
    timestamp: i64,
) -> Result<u64, Error> {
    let start = event_start(timestamp)?;
    let builder =
        CreateScheduledEvent::new(serenity::ScheduledEventType::External, event.name(), start)
            .location("The North Pole")
            .description(event.description())
            .end_time(start + Duration::minutes(5));

    let created = serenity::Builder::execute(builder, http, guild).await?;
    Ok(created.id.get())
}

/// Moves an existing Discord scheduled event to a new start time.
async fn move_event(
    http: &serenity::Http,
    guild: serenity::GuildId,
    event_id: u64,
    timestamp: i64,
) -> Result<(), Error> {
    let start = event_start(timestamp)?;
    let current = guild.scheduled_event(http, event_id, false).await?;
    let duration = current.end_time.map_or(5 * 60, |end| {
        end.unix_timestamp() - current.start_time.unix_timestamp()
    });
    let builder = serenity::EditScheduledEvent::new()
        .start_time(start)
        .end_time(start + Duration::seconds(duration));
    guild.edit_scheduled_event(http, event_id, builder).await?;
    Ok(())
}

/// Checks the state of Secret Santa registrations for a guild
fn registration_state(
    db: &rusqlite::Connection,
    guild_id: &str,
) -> rusqlite::Result<RegistrationState> {
    // Check if an event exists
    let Some(guild) = Guild::get(db, guild_id)? else {
        return Ok(RegistrationState::NoEvent);
    };

    let drawn = has_assignments(db, guild_id)?;
    if drawn {
        return Ok(RegistrationState::AlreadyDrawn);
    }

    // Check if the deadline is passed, but the drawing hasn't happened yet
    if guild
        .drawing_time
        .is_some_and(|ts| ts <= Utc::now().timestamp())
    {
        return Ok(RegistrationState::PastDeadline);
    }

    // None of the above are true, registration is open
    Ok(RegistrationState::Open)
}

/// Checks to see if the Secret Santa drawing has already happened for a guild
fn has_assignments(db: &rusqlite::Connection, guild_id: &str) -> rusqlite::Result<bool> {
    let query = r"
        SELECT EXISTS(
            SELECT 1
            FROM santa_assignments AS a
            JOIN santa_participants AS p
                ON a.participant_id = p.id
            WHERE p.guild_id = ?1
        )
    ";

    db.query_row(query, [guild_id], |row| row.get(0))
}

/// Prints info about the current guild's Secret Santa event
#[poise::command(slash_command)]
pub async fn santa_info(ctx: Context<'_>) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    let db = ctx.data().db.clone();
    let db = db.lock().await;

    let Some(guild) = Guild::get(&db, &guild_id)? else {
        let msg = "No Secret Santa event exists for this server.";
        reply_private(ctx, msg).await?;
        return Ok(());
    };

    // Fetch number of participants
    let num_participants: i64 = db.query_row(
        "SELECT COUNT(*) FROM santa_participants WHERE guild_id = ?1",
        [&guild.guild_id],
        |row| row.get(0),
    )?;

    // Get times
    let draw_display = guild.drawing_time.map_or_else(
        || "Not set".to_string(),
        |ts| format!("<t:{ts}:F> (<t:{ts}:R>)"),
    );
    let gift_display = guild.gifting_time.map_or_else(
        || "Not set".to_string(),
        |ts| format!("<t:{ts}:F> (<t:{ts}:R>)"),
    );

    // Build
    let mut msg = format!(
        "🎅🕵️ Secret Santa Info 🎄🎁\n\
        **Draw Time:** {draw_display}\n\
        **Gift Time:** {gift_display}\n\
        **Participants:** {num_participants}"
    );

    // Add budget and rules link if set
    if let Some(budget) = &guild.budget {
        let _ = write!(msg, "\n**Budget:** {budget}");
    }
    if let Some(url) = &guild.rules_url {
        let _ = write!(msg, "\n**[Rules](<{url}>)**");
    }

    // Get event links and add to message
    if let Some(id) = guild.drawing_event_id {
        let _ = write!(
            msg,
            "\n**[Drawing event](<https://discord.com/events/{guild_id}/{id}>)**"
        );
    }
    if let Some(id) = guild.gifting_event_id {
        let _ = write!(
            msg,
            "\n**[Gifting event](<https://discord.com/events/{guild_id}/{id}>)**"
        );
    }

    ctx.say(msg).await?;

    Ok(())
}

/// Deletes the Secret Santa event for this server.
#[poise::command(
    slash_command,
    default_member_permissions = "MANAGE_EVENTS",
    required_bot_permissions = "MANAGE_EVENTS"
)]
pub async fn santa_delete(ctx: Context<'_>) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        "Requested removal of Secret Santa event"
    );

    // Read the guild, and everyone who needs the role removed.
    // The lock is released at the end of this block, before any Discord requests.
    let found = {
        let db = ctx.data().db.lock().await;
        Guild::get(&db, &guild_id)?
            .map(|guild| -> rusqlite::Result<_> {
                let user_ids = if guild.role_id.is_some() {
                    participant_user_ids(&db, &guild_id)?
                } else {
                    Vec::new()
                };
                Ok((guild, user_ids))
            })
            .transpose()?
    };

    let Some((guild, user_ids)) = found else {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            "Tried to delete Secret Santa, but no event exists"
        );
        let msg = "No Secret Santa event exists for this server.";
        reply_private(ctx, msg).await?;
        return Ok(());
    };

    // Removing the role from everyone can take longer than Discord's 3-second limit
    ctx.defer().await?;

    // Delete Discord scheduled events
    let http = ctx.serenity_context().http.clone();
    if let Some(event_id) = guild.drawing_event_id {
        if let Err(e) = discord_guild.delete_scheduled_event(&http, event_id).await {
            warn!(?e, %guild_id, event_id, "Failed to delete drawing event");
        }
    }
    if let Some(event_id) = guild.gifting_event_id {
        if let Err(e) = discord_guild.delete_scheduled_event(&http, event_id).await {
            warn!(?e, %guild_id, event_id, "Failed to delete gifting event");
        }
    }

    // Take the Secret Santa role away from everyone before deleting the participants
    if let Some(role_id) = guild.role_id {
        let failed = swap_santa_role(&http, discord_guild, &user_ids, Some(role_id), None).await;
        info!(
            %guild_id,
            role_id,
            removed = user_ids.len() - failed.len(),
            failed = failed.len(),
            "Removed Secret Santa role from participants"
        );
    }

    // Delete rows from the DB
    {
        let db = ctx.data().db.lock().await;
        debug!(%guild_id, "Clearing Secret Santa rows from database");
        db.execute("DELETE FROM santa_guilds WHERE guild_id = ?1", [&guild_id])?;
        db.execute(
            "DELETE FROM santa_assignments WHERE participant_id IN (SELECT id FROM santa_participants WHERE guild_id = ?1)",
            [&guild_id],
        )?;
        db.execute(
            "DELETE FROM santa_participants WHERE guild_id = ?1",
            [&guild_id],
        )?;
    }

    ctx.say("Secret Santa event deleted successfully!").await?;
    info!(%guild_id, "Deleted Secret Santa event");

    Ok(())
}

/// Register for this server's Secret Santa
#[poise::command(slash_command)]
pub async fn santa_register(
    ctx: Context<'_>,
    #[description = "Your Steam profile URL"] steam_url: String,
) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    let user_id = ctx.author().id.to_string();

    // Validate URL (simple regex)
    let steam_regex = Regex::new(r"^https?://steamcommunity\.com/(id|profiles)/[a-zA-Z0-9_-]+/?$")?;

    if !steam_regex.is_match(&steam_url) {
        info!(
            %guild_id,
            %user_id,
            "Rejected Secret Santa registration with an invalid Steam URL"
        );
        let msg = "Invalid Steam profile URL. It should look like `https://steamcommunity.com/id/yourname` or `https://steamcommunity.com/profiles/12345678901234567`";
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Get DB lock
    let db = ctx.data().db.clone();
    let db = db.lock().await;

    // Check if registration is open
    match registration_state(&db, &guild_id)? {
        RegistrationState::Open => {}
        RegistrationState::NoEvent => {
            info!(
                %guild_id,
                %user_id,
                "User tried to register for Secret Santa, but no guild event exists"
            );
            let msg =
                "No Secret Santa event exists in this server. Ask an admin to run `/santa_create`.";

            reply_private(ctx, msg).await?;
            return Ok(());
        }
        RegistrationState::AlreadyDrawn => {
            info!(
                %guild_id,
                %user_id,
                "User tried to register for Secret Santa, but guild has already drawn"
            );
            let msg = "Sorry, your server has already drawn Secret Santas this year. Contact a server admin if you think this is a mistake.";
            reply_private(ctx, msg).await?;
            return Ok(());
        }
        RegistrationState::PastDeadline => {
            info!(
                %guild_id,
                %user_id,
                "User tried to register for Secret Santa, but guild registration deadline has already passed"
            );
            let msg = "Sorry, your server's Secret Santa registration deadline has passed. Contact a server admin if you think this is a mistake.";
            reply_private(ctx, msg).await?;
            return Ok(());
        }
    }

    // Check if user already registered
    if Participant::get(&db, &guild_id, &user_id)?.is_some() {
        info!(
            %guild_id,
            %user_id,
            "User tried to register for Secret Santa, but was already registered"
        );
        let msg = "You are already registered for Secret Santa in this server!";
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Check if user needs a role assigned
    let role_id = Guild::get(&db, &guild_id)?.and_then(|g| g.role_id);

    // Insert participant
    let participant = Participant {
        guild_id: guild_id.clone(),
        user_id: user_id.clone(),
        registered_at: Utc::now().timestamp(),
        steam: Some(steam_url.clone()),
    };
    Participant::insert(&db, &participant)?;

    info!(%guild_id, %user_id, "User registered for Secret Santa");

    drop(db);

    let mut msg =
        format!("Successfully registered for Secret Santa! Your Steam profile: {steam_url}");

    if let Some(role_id) = role_id {
        match add_santa_role(ctx.http(), discord_guild, ctx.author().id.get(), role_id).await {
            Ok(()) => {
                info!(%guild_id, %user_id, role_id, "Gave Secret Santa role to user");
            }
            Err(e) => {
                warn!(?e, %guild_id, %user_id, role_id, "Failed to give Secret Santa role to user");
                let _ = write!(
                    msg,
                    "\n-# I couldn't give you the Secret Santa role. Please let an admin know."
                );
            }
        };
    }

    ctx.say(msg).await?;

    Ok(())
}

/// List all Secret Santa participants in this server
#[poise::command(slash_command)]
pub async fn santa_list(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx
        .guild_id()
        .ok_or("Command must be used in a server")?
        .to_string();

    // Get participants from the DB
    let participants: Vec<(String, Option<String>)> = {
        let db = ctx.data().db.clone();
        let db = db.lock().await;

        let mut stmt =
            db.prepare("SELECT user_id, steam FROM santa_participants WHERE guild_id = ?1")?;
        let rows = stmt.query_map([&guild_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?;

        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if participants.is_empty() {
        let msg = "No participants registered for Secret Santa.";
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Build messages, auto-split at 2000 chars
    let mut msg = String::new();
    for (user_id, steam) in participants {
        let line = format!(
            "- <@{}>: <{}>\n",
            user_id,
            steam.unwrap_or_else(|| "No Steam URL".into())
        );
        if msg.len() + line.len() > 2000 {
            ctx.say(&msg).await?;
            msg.clear();
        }
        msg.push_str(&line);
    }
    if !msg.is_empty() {
        ctx.say(&msg).await?;
    }

    Ok(())
}

/// Unregisters you from this server's Secret Santa
#[poise::command(slash_command)]
pub async fn santa_unregister(ctx: Context<'_>) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    let user_id = ctx.author().id.to_string();

    let db = ctx.data().db.clone();
    let db = db.lock().await;

    // Check if registration is open (users can't unregister after registration closes)
    match registration_state(&db, &guild_id)? {
        RegistrationState::Open => {}
        RegistrationState::NoEvent => {
            info!(
                %guild_id,
                %user_id,
                "User tried to unregister from Secret Santa, but no guild event exists"
            );
            let msg = "No Secret Santa event exists in this server, so there's nothing to leave.";
            reply_private(ctx, msg).await?;
            return Ok(());
        }
        RegistrationState::AlreadyDrawn => {
            info!(
                %guild_id,
                %user_id,
                "User tried to unregister from Secret Santa, but guild has already drawn"
            );
            let msg = "Sorry, your server has already drawn Secret Santas this year. Contact a server admin if you need to withdraw from the event.";
            reply_private(ctx, msg).await?;
            return Ok(());
        }
        RegistrationState::PastDeadline => {
            info!(
                %guild_id,
                %user_id,
                "User tried to unregister from Secret Santa, but guild registration deadline has already passed"
            );
            let msg = "Sorry, your server's Secret Santa registration deadline has passed. Contact a server admin if you need to withdraw from the event.";
            reply_private(ctx, msg).await?;
            return Ok(());
        }
    }

    // Check if the user needs a role removed
    let role_id = Guild::get(&db, &guild_id)?.and_then(|g| g.role_id);

    let deleted = db.execute(
        "DELETE FROM santa_participants WHERE guild_id = ?1 AND user_id = ?2",
        [&guild_id, &user_id],
    )?;

    drop(db);

    if deleted == 0 {
        info!(
            %guild_id,
            %user_id,
            "User tried to unregister from Secret Santa, but was not registered"
        );
        let msg = "You were not registered for Secret Santa.";
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    info!(%guild_id, %user_id, "User unregistered from Secret Santa");

    let mut msg = "You have been unregistered from Secret Santa.".to_string();

    // Take away the server's Secret Santa role if one is set
    if let Some(role_id) = role_id {
        match remove_santa_role(ctx.http(), discord_guild, ctx.author().id.get(), role_id).await {
            Ok(()) => {
                info!(%guild_id, %user_id, role_id, "Removed Secret Santa role from user");
            }
            Err(e) => {
                warn!(?e, %guild_id, %user_id, role_id, "Failed to remove Secret Santa role from user");
                let _ = write!(
                    msg,
                    "\n-# I couldn't remove your Secret Santa role. Please let an admin know."
                );
            }
        }
    }

    ctx.say(msg).await?;

    Ok(())
}

/// Assign giftees to all Secret Santa participants.
#[poise::command(slash_command, default_member_permissions = "MANAGE_EVENTS")]
pub async fn santa_shuffle(
    ctx: Context<'_>,
    #[description = "Replace existing assignments and DM everyone again"] force: Option<bool>,
) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    let guild_name = ctx
        .serenity_context()
        .http
        .get_guild(discord_guild)
        .await
        .map_or_else(|_| "this server".to_string(), |g| g.name);

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        "Requested Secret Santa shuffle"
    );

    let db = ctx.data().db.clone();

    // Check to make sure participants aren't already assigned
    let drawn = {
        let db = db.lock().await;
        has_assignments(&db, &guild_id)?
    };
    if drawn && !force.unwrap_or(false) {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            "User tried to shuffle after guild was already shuffled"
        );
        let msg = "This server has already had its Secret Santas assigned. If you want to re-assign, re-run the command with `force: True`";
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Get participants, shuffle, and assign giftees.
    // Skip the gift reminder if its window has already started.
    let guild_id_clone = guild_id.clone();
    let (dm_info, replaced, skipped) =
        tokio::task::spawn_blocking(move || -> rusqlite::Result<_> {
            let mut db = db.blocking_lock();
            let (dms, replaced) = draw_assignments(&mut db, &guild_id_clone)?;
            let skipped = !dms.is_empty()
                && skip_started_reminder(&db, &guild_id_clone, Utc::now().timestamp())?;
            Ok((dms, replaced, skipped))
        })
        .await??;

    if skipped {
        info!(%guild_id, "Skipped Secret Santa gift reminder because its window started before the shuffle");
    }

    if dm_info.is_empty() {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            "Rejected Secret Santa shuffle with too few participants"
        );
        let msg = "Not enough participants to shuffle Secret Santa (need at least 2).";
        reply_private(ctx, msg).await?;
        return Ok(());
    }

    // Notify caller of success
    let response = if replaced > 0 {
        format!("{replaced} Secret Santa assignments reshuffled and stored in the database! DMs will be sent to participants.")
    } else {
        "Secret Santa assignments shuffled and stored in the database! DMs will be sent to participants.".to_string()
    };
    ctx.say(response).await?;

    // Build DM intro
    let intro = if replaced > 0 {
        format!("Secret Santas have been reshuffled in {guild_name}! Your new assigned giftee is")
    } else {
        format!("It's Secret Santa time in {guild_name}! Your assigned giftee is")
    };

    // Send DMs
    let failed = send_assignment_dms(
        &ctx.serenity_context().http,
        &guild_id,
        &guild_name,
        &intro,
        dm_info,
    )
    .await;

    if let Some(report) = failed_dm_report(&failed) {
        ctx.say(report).await?;
    }

    info!(%guild_id, "Secret Santa shuffle completed");
    Ok(())
}

/// Shows who you're the Secret Santa for
#[poise::command(slash_command)]
pub async fn santa_my_giftee(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx
        .guild_id()
        .ok_or("Command must be used in a server")?
        .to_string();
    let user_id = ctx.author().id.to_string();

    info!(%guild_id, %user_id, "User requested their Secret Santa giftee");

    let db = ctx.data().db.clone();
    let (giftee, drawn) = {
        let db = db.lock().await;

        let giftee = get_giftee(&db, &guild_id, &user_id)?;
        let drawn = has_assignments(&db, &guild_id)?;

        (giftee, drawn)
    };

    let giftee_found = giftee.is_some();
    let msg = match (giftee, drawn) {
        (Some(g), _) => {
            let wishlist = g.steam.as_deref().map_or_else(
                || "They didn't provide a Steam wishlist link.".to_string(),
                |steam| format!("Check out their [Steam wishlist]({}).", wishlist_url(steam)),
            );
            format!("Your giftee is <@{}>. {}", g.user_id, wishlist)
        }
        (None, false) => "Secret Santas for this server haven't been drawn yet.".to_string(),
        (None, true) => "You weren't part of this server's Secret Santa.".to_string(),
    };
    debug!(%guild_id, %user_id, has_giftee = giftee_found, drawn, "Answered Secret Santa giftee request");

    reply_private(ctx, msg).await?;

    Ok(())
}

/// Given a `user_id`, looks up who their giftee is (if giftees are assigned)
fn get_giftee(
    db: &rusqlite::Connection,
    guild_id: &str,
    user_id: &str,
) -> rusqlite::Result<Option<Giftee>> {
    db.query_row(
        r"
        SELECT g.user_id, g.steam
        FROM santa_participants AS s
        JOIN santa_assignments AS a
            ON a.participant_id = s.id
        JOIN santa_participants AS g
            ON a.giftee_id = g.id
        WHERE s.guild_id = ?1 AND s.user_id = ?2
    ",
        [guild_id, user_id],
        |row| {
            Ok(Giftee {
                user_id: row.get(0)?,
                steam: row.get(1)?,
            })
        },
    )
    .optional()
}

/// Draws Secret Santa pairs for a guild, replacing any existing ones.
/// Returns the DM info for each pair and how many old pairs were replaced.
fn draw_assignments(
    db: &mut rusqlite::Connection,
    guild_id: &str,
) -> rusqlite::Result<(Vec<AssignmentDm>, usize)> {
    use rand::seq::SliceRandom;
    use rand::thread_rng;

    // Get participants
    let participants: Vec<(i64, String)> = {
        let mut stmt =
            db.prepare("SELECT id, user_id FROM santa_participants WHERE guild_id = ?1")?;
        let rows = stmt
            .query_map([&guild_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    if participants.len() < 2 {
        return Ok((vec![], 0));
    }

    let tx = db.transaction()?;

    // Shuffle
    let mut shuffled = participants;
    shuffled.shuffle(&mut thread_rng());

    // Clear old assignments
    let replaced = tx.execute(
            "DELETE FROM santa_assignments WHERE participant_id IN (SELECT id FROM santa_participants WHERE guild_id = ?1)",
            [&guild_id],
        )?;

    // Assign in a loop, collect DM info
    let mut dm_info = Vec::new();
    for i in 0..shuffled.len() {
        let giver = &shuffled[i];
        let giftee = &shuffled[(i + 1) % shuffled.len()];

        // Insert into DB
        Assignment::insert(
            &tx,
            &Assignment {
                participant: giver.0,
                giftee: giftee.0,
            },
        )?;

        // Fetch giftee Steam
        let mut stmt2 = tx.prepare("SELECT steam FROM santa_participants WHERE id = ?1")?;
        let giftee_steam: String = stmt2
            .query_row([giftee.0], |r| r.get::<_, Option<String>>(0))?
            .unwrap_or_else(|| "No Steam URL".to_string());

        dm_info.push(AssignmentDm {
            giver_id: giver.1.parse().unwrap_or(0),
            giftee_id: giftee.1.parse().unwrap_or(0),
            giftee_steam,
        });
    }

    tx.commit()?;

    Ok((dm_info, replaced))
}

/// Sends each Santa their assignment by DM.
/// Returns a Vec of UIDs for users who the bot failed to DM.
async fn send_assignment_dms(
    http: &serenity::Http,
    guild_id: &str,
    guild_name: &str,
    intro: &str,
    dm_info: Vec<AssignmentDm>,
) -> Vec<u64> {
    let mut failed = Vec::new();
    for AssignmentDm {
        giver_id,
        giftee_id,
        giftee_steam,
    } in dm_info
    {
        let user_id = UserId::new(giver_id);
        match user_id.to_user(http).await {
            Ok(user) => {
                let wishlist = wishlist_url(&giftee_steam);
                let dm_message = serenity::CreateMessage::default()
                    .content(format!(
                        "🎅 {intro} <@{giftee_id}>. Check out their [Steam wishlist]({wishlist}) and run `/santa_info` in {guild_name} to check when your gift should be scheduled to arrive!"
                    ));

                if let Err(e) = user.dm(http, dm_message).await {
                    warn!(
                        ?e,
                        %guild_id,
                        user_id = giver_id,
                        "Failed to send Secret Santa DM"
                    );
                    failed.push(giver_id);
                } else {
                    debug!(%guild_id, user_id = giver_id, "Sent Secret Santa assignment DM");
                }
            }
            Err(e) => {
                warn!(
                    ?e,
                    %guild_id,
                    user_id = giver_id,
                    "Failed to fetch user for Secret Santa DM"
                );
                failed.push(giver_id);
            }
        }
    }

    failed
}

/// Takes the `failed` Vec from `send_assignment_dms` and builds a string listing all of them.
fn failed_dm_report(failed: &[u64]) -> Option<String> {
    if failed.is_empty() {
        return None;
    }

    let failed_list = failed
        .iter()
        .map(|id| format!("<@{id}>"))
        .collect::<Vec<_>>()
        .join(", ");

    Some(format!(
        "I couldn't DM {failed_list}. Run `/santa_my_giftee` in this server to see your giftee, and turn on DMs from server members so you get reminders."
    ))
}

/// Returns a Vec of `DueDraw`s representing all Guilds who have a Santa Drawing set to happen at or
/// before `now`.
fn due_draws(db: &rusqlite::Connection, now: i64) -> rusqlite::Result<Vec<DueDraw>> {
    let mut stmt = db.prepare(
        r"
        SELECT g.guild_id, g.announce_channel_id, g.role_id
        FROM santa_guilds AS g
        WHERE g.draw_at IS NOT NULL
            AND g.draw_at <= ?1
            AND g.auto_draw_attempted_at IS NULL
            AND NOT EXISTS(
                SELECT 1
                FROM santa_assignments AS a
                JOIN santa_participants AS p
                    ON a.participant_id = p.id
                WHERE p.guild_id = g.guild_id
            )
        ",
    )?;
    let due = stmt
        .query_map([now], |row| {
            Ok(DueDraw {
                guild: row.get(0)?,
                channel: row.get(1)?,
                role: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(due)
}

/// Returns a Vec of `DueReminder`s representing all guilds whose Santas are due a gift reminder.
fn due_reminders(db: &rusqlite::Connection, now: i64) -> rusqlite::Result<Vec<DueReminder>> {
    let mut stmt = db.prepare(
        r"
            SELECT g.guild_id, g.announce_channel_id, g.gift_at, g.role_id
            FROM santa_guilds AS g
            WHERE g.gift_at IS NOT NULL
                AND g.reminder_hours > 0
                AND g.reminder_sent_at IS NULL
                AND g.gift_at - g.reminder_hours * 3600 <= ?1
                AND g.gift_at > ?1
                AND EXISTS(
                    SELECT 1
                    FROM santa_assignments AS a
                    JOIN santa_participants AS p
                        ON a.participant_id = p.id
                    WHERE p.guild_id = g.guild_id
                )
        ",
    )?;
    let due = stmt
        .query_map([now], |row| {
            Ok(DueReminder {
                guild_id: row.get(0)?,
                channel_id: row.get(1)?,
                gift_at: row.get(2)?,
                role_id: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(due)
}

/// Marks a guild's automatic draw as attempted, then draws its pairs.
/// Skips the gift reminder if its window has already started.
fn start_auto_draw(
    db: &mut rusqlite::Connection,
    guild_id: &str,
    now: i64,
) -> rusqlite::Result<Vec<AssignmentDm>> {
    db.execute(
        "UPDATE santa_guilds
            SET auto_draw_attempted_at = ?1
        WHERE guild_id = ?2",
        (now, guild_id),
    )?;

    let (dms, _) = draw_assignments(db, guild_id)?;

    // Don't send a reminder right after the assignment DMs
    if !dms.is_empty() && skip_started_reminder(db, guild_id, now)? {
        info!(%guild_id, "Skipped Secret Santa gift reminder because its window started before the draw");
    }

    Ok(dms)
}

/// Marks a guild's reminders as sent, then returns each Santa's existing assignment.
fn start_reminder(
    db: &rusqlite::Connection,
    guild_id: &str,
    now: i64,
) -> rusqlite::Result<Vec<AssignmentDm>> {
    db.execute(
        "UPDATE santa_guilds
            SET reminder_sent_at = ?1
        WHERE guild_id = ?2",
        (now, guild_id),
    )?;

    let mut stmt = db.prepare(
        r"
        SELECT s.user_id, g.user_id, g.steam
        FROM santa_participants AS s
        JOIN santa_assignments AS a
            ON a.participant_id = s.id
        JOIN santa_participants AS g
            ON a.giftee_id = g.id
        WHERE s.guild_id = ?1
        ",
    )?;
    let dms = stmt
        .query_map([guild_id], |row| {
            let giver: String = row.get(0)?;
            let giftee: String = row.get(1)?;
            let steam: Option<String> = row.get(2)?;
            Ok(AssignmentDm {
                giver_id: giver.parse().unwrap_or(0),
                giftee_id: giftee.parse().unwrap_or(0),
                giftee_steam: steam.unwrap_or_else(|| "No Steam URL".to_string()),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(dms)
}

/// Marks a guild's gift reminder as sent if its window has already started.
/// Returns whether a reminder was skipped.
fn skip_started_reminder(
    db: &rusqlite::Connection,
    guild_id: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let skipped = db.execute(
        "UPDATE santa_guilds
            SET reminder_sent_at = ?1
        WHERE guild_id = ?2
            AND gift_at IS NOT NULL
            AND reminder_hours > 0
            AND reminder_sent_at IS NULL
            AND gift_at - reminder_hours * 3600 <= ?1",
        (now, guild_id),
    )?;

    Ok(skipped > 0)
}

/// Posts a message to a guild's Secret Santa announcement channel if it has one.
async fn announce(http: &serenity::Http, guild_id: &str, channel_id: Option<u64>, text: &str) {
    let Some(channel_id) = channel_id else {
        warn!(
            %guild_id,
            "Tried to send a Secret Santa announcement in a guild that has no `channel_id`"
        );
        return;
    };
    if let Err(e) = serenity::ChannelId::new(channel_id).say(http, text).await {
        warn!(?e, %guild_id, channel_id, "Could not send Secret Santa announcement");
    }
}

/// Puts a role mention in front of an announcement if the server has a Secret Santa role.
fn with_role_ping(role_id: Option<u64>, text: &str) -> String {
    role_id.map_or_else(|| text.to_string(), |id| format!("<@&{id}> {text}"))
}

/// Replies with a message only the person who ran the command can see.
async fn reply_private(ctx: Context<'_>, msg: impl Into<String>) -> Result<(), Error> {
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Runs one guild's automatic Secret Santa draw and announces the result.
async fn run_auto_draw(http: &serenity::Http, db: &Mutex<rusqlite::Connection>, due: DueDraw) {
    let DueDraw {
        guild: guild_id,
        channel: channel_id,
        role: role_id,
    } = due;
    info!(%guild_id, "Running automatic Secret Santa draw");

    let result = {
        let mut db = db.lock().await;
        start_auto_draw(&mut db, &guild_id, Utc::now().timestamp())
    };
    // Lock released here, before any network calls

    let dms = match result {
        Ok(dms) => dms,
        Err(e) => {
            error!(?e, %guild_id, "Automatic Secret Santa draw failed");
            return;
        }
    };

    if dms.is_empty() {
        info!(%guild_id, "Not enough participants for automatic Secret Santa draw");
        announce(http, &guild_id, channel_id, "There were not enough participants to draw Secret Santas. After more people register, an admin can run `/santa_shuffle` to try again.").await;
        return;
    }

    info!(%guild_id, santas = dms.len(), "Drew Secret Santas, sending DMs");

    let guild_name = match guild_id.parse::<u64>() {
        Ok(id) => http
            .get_guild(serenity::GuildId::new(id))
            .await
            .map_or_else(
                |e| {
                    warn!(?e, %guild_id, "Could not look up server name");
                    "this server".to_string()
                },
                |g| g.name,
            ),
        Err(e) => {
            error!(?e, %guild_id, "Stored guild ID is not a valid number");
            "this server".to_string()
        }
    };

    let failed = send_assignment_dms(
        http,
        &guild_id,
        &guild_name,
        &format!("It's Secret Santa time in {guild_name}! Your assigned giftee is"),
        dms,
    )
    .await;

    info!(%guild_id, failed = failed.len(), "Sent Secret Santa assignment DMs");

    let intro =
        "🎅 Secret Santas have been drawn! Check your DMs to see whose Santa you get to be!";

    let text = failed_dm_report(&failed)
        .map_or_else(|| intro.into(), |report| format!("{intro}\n{report}"));

    announce(http, &guild_id, channel_id, &with_role_ping(role_id, &text)).await;
}

/// Sends one guild's Secret Santa gift reminders and announces any failed DMs.
async fn run_reminders(http: &serenity::Http, db: &Mutex<rusqlite::Connection>, due: DueReminder) {
    let DueReminder {
        guild_id,
        channel_id,
        gift_at,
        role_id,
    } = due;

    info!(%guild_id, gift_at, "Running Secret Santa gift reminders");

    let result = {
        let db = db.lock().await;
        start_reminder(&db, &guild_id, Utc::now().timestamp())
    };
    // Lock released here, before any network calls

    let dms = match result {
        Ok(dms) => dms,
        Err(e) => {
            error!(?e, %guild_id, "Secret Santa gift reminders failed");
            return;
        }
    };

    if dms.is_empty() {
        warn!(
            %guild_id,
            "Secret Santa reminders were due, but no assignments were found"
        );
        return;
    }

    info!(%guild_id, santas = dms.len(), "Found Secret Santa assignments, sending gift reminders");

    let guild_name = match guild_id.parse::<u64>() {
        Ok(id) => http
            .get_guild(serenity::GuildId::new(id))
            .await
            .map_or_else(
                |e| {
                    warn!(?e, %guild_id, "Could not look up server name");
                    "this server".to_string()
                },
                |g| g.name,
            ),
        Err(e) => {
            error!(?e, %guild_id, "Stored guild ID is not a valid number");
            "this server".to_string()
        }
    };

    let intro = format!(
        "Reminder: Secret Santa gifts in {guild_name} are due <t:{gift_at}:F> (<t:{gift_at}:R>)! Your giftee is"
    );
    let failed = send_assignment_dms(http, &guild_id, &guild_name, &intro, dms).await;

    info!(%guild_id, failed = failed.len(), "Sent Secret Santa gift reminders");

    let mut text = format!(
        "🎅 Reminder: Secret Santa gifts are due <t:{gift_at}:F> (<t:{gift_at}:R>)! Run `/santa_my_giftee` if you forgot who you're shopping for."
    );
    if let Some(report) = failed_dm_report(&failed) {
        let _ = write!(text, "\n{report}");
    }

    announce(http, &guild_id, channel_id, &with_role_ping(role_id, &text)).await;
}

/// Checks for due Secret Santa draws and gift reminders once a minute and runs them.
pub async fn santa_scheduler(http: Arc<serenity::Http>, db: Arc<Mutex<rusqlite::Connection>>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));

    // If a tick takes too long, wait before the next one instead of firing back-to-back
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    info!("Started Secret Santa scheduler");

    loop {
        interval.tick().await;

        // Draws run first, so pairs exist before any reminder due in the same tick
        let due = {
            let db = db.lock().await;
            due_draws(&db, Utc::now().timestamp())
        };

        match due {
            Err(e) => {
                error!(?e, "Failed to check for due Secret Santa drawings");
            }
            Ok(due) => {
                for draw in due {
                    run_auto_draw(&http, &db, draw).await;
                }
            }
        }

        let due = {
            let db = db.lock().await;
            due_reminders(&db, Utc::now().timestamp())
        };

        match due {
            Err(e) => {
                error!(?e, "Failed to check for due Secret Santa gift reminders");
            }
            Ok(due) => {
                for reminder in due {
                    run_reminders(&http, &db, reminder).await;
                }
            }
        }
    }
}

/// Takes a user's Steam profile URL and returns their wishlist URL.
fn wishlist_url(steam: &str) -> String {
    let p = steam.trim_end_matches('/');
    format!("{p}/wishlist")
}

/// Returns the Discord user IDs of all Secret Santa participants in a guild.
/// Skips any stored ID that isn't a valid number.
fn participant_user_ids(db: &rusqlite::Connection, guild_id: &str) -> rusqlite::Result<Vec<u64>> {
    let mut stmt = db.prepare("SELECT user_id FROM santa_participants WHERE guild_id = ?1")?;
    let user_ids = stmt
        .query_map([guild_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(user_ids
        .into_iter()
        .filter_map(|id| id.parse().ok())
        .collect())
}

/// Gives a member the server's Secret Santa role.
async fn add_santa_role(
    http: &serenity::Http,
    guild: serenity::GuildId,
    user_id: u64,
    role_id: u64,
) -> Result<(), Error> {
    http.add_member_role(
        guild,
        serenity::UserId::new(user_id),
        serenity::RoleId::new(role_id),
        Some("Registered for Secret Santa"),
    )
    .await?;
    Ok(())
}

/// Removes the server's Secret Santa role from a member.
async fn remove_santa_role(
    http: &serenity::Http,
    guild: serenity::GuildId,
    user_id: u64,
    role_id: u64,
) -> Result<(), Error> {
    http.remove_member_role(
        guild,
        serenity::UserId::new(user_id),
        serenity::RoleId::new(role_id),
        Some("Unregistered from Secret Santa"),
    )
    .await?;
    Ok(())
}

/// Moves participants from one Secret Santa role to another.
/// With no old role there's nothing to remove, and with no new role the old one is just removed.
/// Returns the users whose primary change failed: the add when setting a role, the removal when clearing one.
async fn swap_santa_role(
    http: &serenity::Http,
    guild: serenity::GuildId,
    user_ids: &[u64],
    old_role_id: Option<u64>,
    new_role_id: Option<u64>,
) -> Vec<u64> {
    let guild_id = guild.get();
    let mut failed = Vec::new();

    for &user_id in user_ids {
        if let Some(old) = old_role_id {
            if let Err(e) = remove_santa_role(http, guild, user_id, old).await {
                warn!(
                    ?e,
                    guild_id,
                    user_id,
                    role_id = old,
                    "Failed to remove Secret Santa role"
                );
                if new_role_id.is_none() {
                    failed.push(user_id);
                }
            }
        }
        if let Some(new) = new_role_id {
            if let Err(e) = add_santa_role(http, guild, user_id, new).await {
                warn!(
                    ?e,
                    guild_id,
                    user_id,
                    role_id = new,
                    "Failed to give Secret Santa role"
                );
                failed.push(user_id);
            }
        }
    }

    failed
}

/// Checks that the bot can give out a role.
/// The role must sit below the bot's highest role, and can't be @everyone or managed by an integration.
async fn bot_can_manage_role(
    ctx: Context<'_>,
    guild: serenity::GuildId,
    role: &serenity::Role,
) -> Result<bool, Error> {
    let bot = guild.member(ctx, ctx.framework().bot_id).await?;
    let roles = guild.roles(ctx).await?;
    let top = bot
        .roles
        .iter()
        .filter_map(|id| roles.get(id))
        .map(|r| r.position)
        .max()
        .unwrap_or(0);

    Ok(top > role.position && !role.managed && role.id.get() != guild.get())
}

/// Sets the role given to everyone registered for this server's Secret Santa.
#[poise::command(
    slash_command,
    default_member_permissions = "MANAGE_ROLES",
    required_bot_permissions = "MANAGE_ROLES"
)]
pub async fn santa_set_role(
    ctx: Context<'_>,
    #[description = "Role to give everyone who registers for Secret Santa"] role: serenity::Role,
) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();
    let role_id = role.id.get();

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        role_id,
        "Requested Secret Santa role update"
    );

    ctx.defer_ephemeral().await?;

    // Check the role before saving anything
    if !bot_can_manage_role(ctx, discord_guild, &role).await? {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            role_id,
            "Rejected Secret Santa role the bot can't manage"
        );
        ctx.say("I can't give out that role. It can't be @everyone or a role managed by another app/bot, and my role has to be above it in Server Settings > Roles.")
            .await?;
        return Ok(());
    }

    // Save the role, and get the old role and everyone who already registered.
    // The lock is released at the end of this block, before any Discord requests.
    let found = {
        let db = ctx.data().db.lock().await;
        Guild::get(&db, &guild_id)?
            .map(|guild| -> rusqlite::Result<_> {
                Guild::set_role(&db, &guild_id, role_id)?;
                Ok((participant_user_ids(&db, &guild_id)?, guild.role_id))
            })
            .transpose()?
    };

    let Some((user_ids, old_role_id)) = found else {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            "Tried to set a Secret Santa role, but no event exists"
        );
        ctx.say("No Secret Santa event exists for this server! Run `/santa_create` first.")
            .await?;
        return Ok(());
    };

    // Only remove the old role if it's actually being replaced
    let old_role_id = old_role_id.filter(|&old| old != role_id);

    // Move everyone who already registered from the old role to the new one
    let http = &ctx.serenity_context().http;
    let failed = swap_santa_role(http, discord_guild, &user_ids, old_role_id, Some(role_id)).await;
    let given = user_ids.len() - failed.len();

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        role_id,
        old_role_id,
        given,
        failed = failed.len(),
        "Set Secret Santa role"
    );

    let mut msg = format!(
        "Set the Secret Santa role to <@&{role_id}>. Gave it to {given} of {} registered participants.",
        user_ids.len()
    );
    if let Some(old) = old_role_id {
        let _ = write!(msg, "\nRemoved <@&{old}> from everyone.");
    }
    if !failed.is_empty() {
        let failed_list = failed
            .iter()
            .map(|id| format!("<@{id}>"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(msg, "\nCouldn't give it to: {failed_list}");
    }
    ctx.say(msg).await?;

    Ok(())
}

/// Removes the Secret Santa role from everyone and stops giving it out.
#[poise::command(
    slash_command,
    default_member_permissions = "MANAGE_ROLES",
    required_bot_permissions = "MANAGE_ROLES"
)]
pub async fn santa_clear_role(ctx: Context<'_>) -> Result<(), Error> {
    let discord_guild = ctx.guild_id().ok_or("Command must be used in a server")?;
    let guild_id = discord_guild.to_string();

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        "Requested Secret Santa role removal"
    );

    ctx.defer_ephemeral().await?;

    // Clear the role, and get the old role and everyone who registered.
    // The lock is released at the end of this block, before any Discord requests.
    let found = {
        let db = ctx.data().db.lock().await;
        Guild::get(&db, &guild_id)?
            .map(|guild| -> rusqlite::Result<_> {
                Guild::clear_role(&db, &guild_id)?;
                Ok((participant_user_ids(&db, &guild_id)?, guild.role_id))
            })
            .transpose()?
    };

    let Some((user_ids, old_role_id)) = found else {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            "Tried to clear a Secret Santa role, but no event exists"
        );
        ctx.say("No Secret Santa event exists for this server! Run `/santa_create` first.")
            .await?;
        return Ok(());
    };

    let Some(old_role_id) = old_role_id else {
        info!(
            %guild_id,
            user_id = %ctx.author().id,
            "Tried to clear a Secret Santa role, but none was set"
        );
        ctx.say("This server doesn't have a Secret Santa role set.")
            .await?;
        return Ok(());
    };

    let http = &ctx.serenity_context().http;
    let failed = swap_santa_role(http, discord_guild, &user_ids, Some(old_role_id), None).await;
    let removed = user_ids.len() - failed.len();

    info!(
        %guild_id,
        user_id = %ctx.author().id,
        role_id = old_role_id,
        removed,
        failed = failed.len(),
        "Cleared Secret Santa role"
    );

    let mut msg = format!(
        "Stopped giving out <@&{old_role_id}>. Removed it from {removed} of {} registered participants.",
        user_ids.len()
    );
    if !failed.is_empty() {
        let failed_list = failed
            .iter()
            .map(|id| format!("<@{id}>"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(msg, "\nCouldn't remove it from: {failed_list}");
    }
    ctx.say(msg).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::db;

    use super::*;

    /// Guild ID used by every test
    const GUILD: &str = "8675309";

    /// Prepares a connection to a virtual in-memory database
    fn setup() -> rusqlite::Connection {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();

        db::migrate(&mut conn).unwrap();

        conn
    }

    /// Adds a participant into a simulated Secret Santa event
    fn add_participant(conn: &rusqlite::Connection, user_id: &str) -> i64 {
        let p = Participant {
            guild_id: String::from(GUILD),
            user_id: String::from(user_id),
            registered_at: Utc::now().timestamp(),
            steam: None,
        };
        Participant::insert(conn, &p).unwrap()
    }

    /// Creates the test guild with optional draw and gift times
    fn create_guild(conn: &rusqlite::Connection, draw_at: Option<i64>, gift_at: Option<i64>) {
        Guild::create(conn, GUILD, draw_at, gift_at, None, None, None).unwrap();
    }

    /// Creates the test guild with two participants and draws their pairs
    fn drawn_guild(conn: &mut rusqlite::Connection, gift_at: Option<i64>) {
        create_guild(conn, None, gift_at);
        add_participant(conn, "1");
        add_participant(conn, "2");
        draw_assignments(conn, GUILD).unwrap();
    }

    #[test]
    fn guild_event_missing() {
        let conn = setup();

        assert_eq!(
            registration_state(&conn, GUILD).unwrap(),
            RegistrationState::NoEvent
        );
    }

    #[test]
    fn guild_event_open() {
        let conn = setup();

        create_guild(&conn, None, None);

        assert_eq!(
            registration_state(&conn, GUILD).unwrap(),
            RegistrationState::Open
        );
    }

    #[test]
    fn guild_event_deadline_passed() {
        let conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() - 60), None);

        assert_eq!(
            registration_state(&conn, GUILD).unwrap(),
            RegistrationState::PastDeadline
        );
    }

    #[test]
    fn guild_event_drawn() {
        let conn = setup();

        create_guild(&conn, None, None);

        let p1_id = add_participant(&conn, "1");
        let p2_id = add_participant(&conn, "2");

        Assignment::insert(
            &conn,
            &Assignment {
                participant: p1_id,
                giftee: p2_id,
            },
        )
        .unwrap();

        assert_eq!(
            registration_state(&conn, GUILD).unwrap(),
            RegistrationState::AlreadyDrawn
        );
    }

    #[test]
    fn no_assignments_before_draw() {
        let conn = setup();

        create_guild(&conn, None, None);

        add_participant(&conn, "1");
        add_participant(&conn, "2");

        assert!(!has_assignments(&conn, GUILD).unwrap());
    }

    #[test]
    fn assignments_after_draw() {
        let conn = setup();

        create_guild(&conn, None, None);

        let p1_id = add_participant(&conn, "1");
        let p2_id = add_participant(&conn, "2");

        Assignment::insert(
            &conn,
            &Assignment {
                participant: p1_id,
                giftee: p2_id,
            },
        )
        .unwrap();

        assert!(has_assignments(&conn, GUILD).unwrap());
    }

    #[test]
    fn dm_report_empty_returns_none() {
        let failed: Vec<u64> = Vec::new();

        assert!(failed_dm_report(&failed).is_none());
    }

    #[test]
    fn dm_report_contains_ids() {
        let failed = [1, 2];

        let report = failed_dm_report(&failed).unwrap();
        assert!(report.contains("<@1>"));
        assert!(report.contains("<@2>"));
        assert!(report.contains("/santa_my_giftee"));
    }

    #[test]
    fn draw_pairs_everyone_once() {
        let mut conn = setup();

        create_guild(&conn, None, None);
        add_participant(&conn, "1");
        add_participant(&conn, "2");
        add_participant(&conn, "3");

        let (dms, replaced) = draw_assignments(&mut conn, GUILD).unwrap();

        assert_eq!(dms.len(), 3);
        assert_eq!(replaced, 0);

        // Nobody drew themselves
        assert!(dms.iter().all(|d| d.giver_id != d.giftee_id));

        // Everyone gives exactly once and receives exactly once
        let mut givers: Vec<u64> = dms.iter().map(|d| d.giver_id).collect();
        let mut giftees: Vec<u64> = dms.iter().map(|d| d.giftee_id).collect();
        givers.sort_unstable();
        giftees.sort_unstable();
        assert_eq!(givers, [1, 2, 3]);
        assert_eq!(giftees, [1, 2, 3]);
    }

    #[test]
    fn draw_needs_two_participants() {
        let mut conn = setup();

        create_guild(&conn, None, None);
        add_participant(&conn, "1");

        let (dms, replaced) = draw_assignments(&mut conn, GUILD).unwrap();

        assert!(dms.is_empty());
        assert_eq!(replaced, 0);
    }

    #[test]
    fn draw_replaces_existing() {
        let mut conn = setup();

        create_guild(&conn, None, None);
        add_participant(&conn, "1");
        add_participant(&conn, "2");
        add_participant(&conn, "3");

        draw_assignments(&mut conn, GUILD).unwrap();
        let (dms, replaced) = draw_assignments(&mut conn, GUILD).unwrap();

        assert_eq!(dms.len(), 3);
        assert_eq!(replaced, 3);
    }

    #[test]
    fn draw_date_due_guild_returned() {
        let conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() - 600), None);

        let expected = [DueDraw {
            guild: GUILD.to_string(),
            channel: None,
            role: None,
        }];

        assert_eq!(due_draws(&conn, Utc::now().timestamp()).unwrap(), expected);
    }

    #[test]
    fn draw_date_future_guild_not_returned() {
        let conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() + 600), None);

        assert_eq!(
            due_draws(&conn, Utc::now().timestamp()).unwrap(),
            Vec::<DueDraw>::new()
        );
    }

    #[test]
    fn draw_date_none_guild_not_returned() {
        let conn = setup();

        create_guild(&conn, None, None);

        assert_eq!(
            due_draws(&conn, Utc::now().timestamp()).unwrap(),
            Vec::<DueDraw>::new()
        );
    }

    #[test]
    fn already_drawn_guild_not_returned() {
        let mut conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() - 600), None);
        add_participant(&conn, "1");
        add_participant(&conn, "2");
        draw_assignments(&mut conn, GUILD).unwrap();

        assert_eq!(
            due_draws(&conn, Utc::now().timestamp()).unwrap(),
            Vec::<DueDraw>::new()
        );
    }

    #[test]
    fn already_attempted_draw_guild_not_returned() {
        let conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() - 600), None);

        conn.execute(
            "UPDATE santa_guilds
                SET auto_draw_attempted_at = ?1
            WHERE guild_id = ?2",
            (Utc::now().timestamp() - 300, GUILD),
        )
        .unwrap();

        assert_eq!(
            due_draws(&conn, Utc::now().timestamp()).unwrap(),
            Vec::<DueDraw>::new()
        );
    }

    #[test]
    fn auto_draw_works_once() {
        let mut conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() - 600), None);
        add_participant(&conn, "1");
        add_participant(&conn, "2");

        let dms = start_auto_draw(&mut conn, GUILD, Utc::now().timestamp()).unwrap();

        assert_eq!(dms.len(), 2);
        assert_eq!(
            due_draws(&conn, Utc::now().timestamp()).unwrap(),
            Vec::<DueDraw>::new()
        );
    }

    #[test]
    fn auto_draw_quits_one_participant() {
        let mut conn = setup();

        create_guild(&conn, Some(Utc::now().timestamp() - 600), None);
        add_participant(&conn, "1");

        let dms = start_auto_draw(&mut conn, GUILD, Utc::now().timestamp()).unwrap();

        // No DMs should be sent when there is only one participant
        assert!(dms.is_empty());

        // The `auto_draw_attempted_at` field is still set on failure
        assert_eq!(
            due_draws(&conn, Utc::now().timestamp()).unwrap(),
            Vec::<DueDraw>::new()
        );
    }

    #[test]
    fn get_giftee_before_draw() {
        let conn = setup();

        create_guild(&conn, None, None);

        add_participant(&conn, "1");
        add_participant(&conn, "2");

        assert!(get_giftee(&conn, GUILD, "1").unwrap().is_none());
    }

    #[test]
    fn get_giftee_after_draw() {
        let mut conn = setup();

        drawn_guild(&mut conn, None);

        assert_eq!(
            get_giftee(&conn, GUILD, "1").unwrap(),
            Some(Giftee {
                user_id: "2".to_string(),
                steam: None
            })
        );
    }

    #[test]
    fn get_giftee_not_participant() {
        let mut conn = setup();

        drawn_guild(&mut conn, None);

        assert!(get_giftee(&conn, GUILD, "3").unwrap().is_none());
    }

    #[test]
    fn wishlist_url_trimmed() {
        assert_eq!(
            wishlist_url("steamcommunity.com/id/fakename/"),
            "steamcommunity.com/id/fakename/wishlist"
        );
        assert_eq!(
            wishlist_url("steamcommunity.com/id/fakename"),
            "steamcommunity.com/id/fakename/wishlist"
        );
    }

    #[test]
    fn set_details_stores_values() {
        let conn = setup();

        create_guild(&conn, None, None);

        Guild::set_details(
            &conn,
            GUILD,
            Some("1 billion dollars"),
            Some("https://github.com/klercke/protobot"),
        )
        .unwrap();

        let g = Guild::get(&conn, GUILD).unwrap().unwrap();

        assert_eq!(g.budget, Some("1 billion dollars".to_string()));
        assert_eq!(
            g.rules_url,
            Some("https://github.com/klercke/protobot".to_string())
        );
    }

    #[test]
    fn set_details_change_one_value() {
        let conn = setup();

        create_guild(&conn, None, None);

        Guild::set_details(
            &conn,
            GUILD,
            Some("1 billion dollars"),
            Some("https://github.com/klercke/protobot"),
        )
        .unwrap();

        Guild::set_details(
            &conn,
            GUILD,
            Some("1 trillion dollars (inflation :())"),
            None,
        )
        .unwrap();

        let g = Guild::get(&conn, GUILD).unwrap().unwrap();

        assert_eq!(
            g.budget,
            Some("1 trillion dollars (inflation :())".to_string())
        );
        assert_eq!(
            g.rules_url,
            Some("https://github.com/klercke/protobot".to_string())
        );
    }

    #[test]
    fn validate_details_accepts_valid() {
        assert!(validate_details(Some("$25"), Some("https://example.com/rules")).is_ok());
    }

    #[test]
    fn validate_details_accepts_none() {
        assert!(validate_details(None, None).is_ok());
    }

    #[test]
    fn validate_details_rejects_long_budget() {
        let budget = "a".repeat(MAX_BUDGET_LEN + 1);

        assert!(validate_details(Some(&budget), None).is_err());
    }

    #[test]
    fn validate_details_counts_characters_not_bytes() {
        // "€" is 3 bytes but 1 character, so this is exactly at the limit
        let budget = "€".repeat(MAX_BUDGET_LEN);

        assert!(validate_details(Some(&budget), None).is_ok());
    }

    #[test]
    fn validate_details_rejects_http_rules_url() {
        assert!(validate_details(None, Some("http://example.com/rules")).is_err());
    }

    #[test]
    fn new_guild_reminds_24_hours_before() {
        let conn = setup();

        create_guild(&conn, None, None);

        assert_eq!(
            Guild::get(&conn, GUILD).unwrap().unwrap().reminder_hours,
            24
        );
    }

    #[test]
    fn reminder_due_inside_window() {
        let mut conn = setup();
        let now = Utc::now().timestamp();
        let gift_at = now + 3600;

        drawn_guild(&mut conn, Some(gift_at));

        let expected = [DueReminder {
            guild_id: GUILD.to_string(),
            channel_id: None,
            gift_at,
            role_id: None,
        }];

        assert_eq!(due_reminders(&conn, now).unwrap(), expected);
    }

    #[test]
    fn reminder_not_due_before_window() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, Some(now + 48 * 3600));

        assert_eq!(
            due_reminders(&conn, now).unwrap(),
            Vec::<DueReminder>::new()
        );
    }

    #[test]
    fn reminder_not_due_after_gift_time() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, Some(now - 60));

        assert_eq!(
            due_reminders(&conn, now).unwrap(),
            Vec::<DueReminder>::new()
        );
    }

    #[test]
    fn reminder_not_due_before_draw() {
        let conn = setup();
        let now = Utc::now().timestamp();

        create_guild(&conn, None, Some(now + 3600));
        add_participant(&conn, "1");
        add_participant(&conn, "2");

        assert_eq!(
            due_reminders(&conn, now).unwrap(),
            Vec::<DueReminder>::new()
        );
    }

    #[test]
    fn reminder_not_due_when_turned_off() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, Some(now + 3600));
        conn.execute(
            "UPDATE santa_guilds SET reminder_hours = 0 WHERE guild_id = ?1",
            [GUILD],
        )
        .unwrap();

        assert_eq!(
            due_reminders(&conn, now).unwrap(),
            Vec::<DueReminder>::new()
        );
    }

    #[test]
    fn reminder_sent_only_once() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, Some(now + 3600));

        let dms = start_reminder(&conn, GUILD, now).unwrap();

        assert_eq!(dms.len(), 2);
        assert_eq!(
            due_reminders(&conn, now).unwrap(),
            Vec::<DueReminder>::new()
        );
    }

    #[test]
    fn reminder_keeps_assignments() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, Some(now + 3600));

        let before_1 = get_giftee(&conn, GUILD, "1").unwrap();
        let before_2 = get_giftee(&conn, GUILD, "2").unwrap();

        start_reminder(&conn, GUILD, now).unwrap();

        assert_eq!(get_giftee(&conn, GUILD, "1").unwrap(), before_1);
        assert_eq!(get_giftee(&conn, GUILD, "2").unwrap(), before_2);
    }

    #[test]
    fn new_guild_has_no_role() {
        let conn = setup();

        create_guild(&conn, None, None);

        assert_eq!(Guild::get(&conn, GUILD).unwrap().unwrap().role_id, None);
    }

    #[test]
    fn set_role_stores_role() {
        let conn = setup();

        create_guild(&conn, None, None);
        Guild::set_role(&conn, GUILD, 1234).unwrap();

        assert_eq!(
            Guild::get(&conn, GUILD).unwrap().unwrap().role_id,
            Some(1234)
        );
    }

    #[test]
    fn set_role_replaces_role() {
        let conn = setup();

        create_guild(&conn, None, None);
        Guild::set_role(&conn, GUILD, 1234).unwrap();
        Guild::set_role(&conn, GUILD, 5678).unwrap();

        assert_eq!(
            Guild::get(&conn, GUILD).unwrap().unwrap().role_id,
            Some(5678)
        );
    }

    #[test]
    fn participant_user_ids_returns_registered() {
        let conn = setup();

        create_guild(&conn, None, None);
        add_participant(&conn, "1");
        add_participant(&conn, "2");

        let mut ids = participant_user_ids(&conn, GUILD).unwrap();
        ids.sort_unstable();

        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn participant_user_ids_ignores_other_guilds() {
        let conn = setup();

        create_guild(&conn, None, None);
        add_participant(&conn, "1");

        // A second server with its own participant
        Guild::create(&conn, "42", None, None, None, None, None).unwrap();
        Participant::insert(
            &conn,
            &Participant {
                guild_id: "42".to_string(),
                user_id: "2".to_string(),
                registered_at: Utc::now().timestamp(),
                steam: None,
            },
        )
        .unwrap();

        assert_eq!(participant_user_ids(&conn, GUILD).unwrap(), [1]);
    }

    #[test]
    fn participant_user_ids_skips_invalid_ids() {
        let conn = setup();

        create_guild(&conn, None, None);
        add_participant(&conn, "1");
        add_participant(&conn, "not-a-number");

        assert_eq!(participant_user_ids(&conn, GUILD).unwrap(), [1]);
    }

    #[test]
    fn clear_role_removes_role() {
        let conn = setup();

        create_guild(&conn, None, None);
        Guild::set_role(&conn, GUILD, 1234).unwrap();
        Guild::clear_role(&conn, GUILD).unwrap();

        assert_eq!(Guild::get(&conn, GUILD).unwrap().unwrap().role_id, None);
    }

    #[test]
    fn role_ping_added_when_role_set() {
        assert_eq!(with_role_ping(Some(42), "Hello"), "<@&42> Hello");
    }

    #[test]
    fn role_ping_skipped_without_role() {
        assert_eq!(with_role_ping(None, "Hello"), "Hello");
    }

    #[test]
    fn set_event_id_stores_each_event() {
        let conn = setup();

        create_guild(&conn, None, None);
        Guild::set_event_id(&conn, GUILD, SantaEvent::Drawing, 111).unwrap();
        Guild::set_event_id(&conn, GUILD, SantaEvent::Gifting, 222).unwrap();

        let g = Guild::get(&conn, GUILD).unwrap().unwrap();
        assert_eq!(g.drawing_event_id, Some(111));
        assert_eq!(g.gifting_event_id, Some(222));
    }

    #[test]
    fn validate_time_accepts_future() {
        let now = Utc::now().timestamp();
        assert!(validate_time(now + 3600, now).is_ok());
    }

    #[test]
    fn validate_time_rejects_past() {
        let now = Utc::now().timestamp();
        assert!(validate_time(now - 3600, now).is_err());
    }

    #[test]
    fn validate_time_rejects_now() {
        let now = Utc::now().timestamp();
        assert!(validate_time(now, now).is_err());
    }

    #[test]
    fn validate_time_rejects_out_of_range() {
        assert!(validate_time(99_999_999_999_999, 0).is_err());
    }

    #[test]
    fn validate_order_accepts_gift_after_draw() {
        assert!(validate_order(Some(100), Some(200)).is_ok());
    }

    #[test]
    fn validate_order_rejects_gift_before_draw() {
        assert!(validate_order(Some(200), Some(100)).is_err());
    }

    #[test]
    fn validate_order_rejects_same_time() {
        assert!(validate_order(Some(100), Some(100)).is_err());
    }

    #[test]
    fn validate_order_accepts_missing_time() {
        assert!(validate_order(None, Some(100)).is_ok());
        assert!(validate_order(Some(100), None).is_ok());
    }

    #[test]
    fn draw_inside_reminder_window_skips_reminder() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        create_guild(&conn, Some(now - 60), Some(now + 3600));
        add_participant(&conn, "1");
        add_participant(&conn, "2");

        start_auto_draw(&mut conn, GUILD, now).unwrap();

        assert_eq!(
            due_reminders(&conn, now).unwrap(),
            Vec::<DueReminder>::new()
        );
    }

    #[test]
    fn draw_before_reminder_window_keeps_reminder() {
        let mut conn = setup();
        let now = Utc::now().timestamp();
        let gift_at = now + 48 * 3600;

        create_guild(&conn, Some(now - 60), Some(gift_at));
        add_participant(&conn, "1");
        add_participant(&conn, "2");

        start_auto_draw(&mut conn, GUILD, now).unwrap();

        let expected = [DueReminder {
            guild_id: GUILD.to_string(),
            channel_id: None,
            gift_at,
            role_id: None,
        }];

        // One hour before gifts, inside the default 24 hour window
        assert_eq!(due_reminders(&conn, gift_at - 3600).unwrap(), expected);
    }

    #[test]
    fn skip_reminder_ignores_reminders_turned_off() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, Some(now + 3600));
        conn.execute(
            "UPDATE santa_guilds SET reminder_hours = 0 WHERE guild_id = ?1",
            [GUILD],
        )
        .unwrap();

        assert!(!skip_started_reminder(&conn, GUILD, now).unwrap());
    }

    #[test]
    fn skip_reminder_needs_gift_time() {
        let mut conn = setup();
        let now = Utc::now().timestamp();

        drawn_guild(&mut conn, None);

        assert!(!skip_started_reminder(&conn, GUILD, now).unwrap());
    }
}
