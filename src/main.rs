// Module imports
mod commands;
mod db;
mod holidays;
mod santa;

// Imports
use poise::serenity_prelude::{self as serenity, ActivityData};
use rand::{rngs::SmallRng, Rng, SeedableRng};
use regex::Regex;
use rusqlite::Connection;
use std::{
    env,
    fs::create_dir_all,
    sync::{Arc, LazyLock},
};
use tokio::sync::Mutex;
use tracing::{debug, error, info};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{filter::LevelFilter, prelude::*};

// Types used by command functions
type Error = Box<dyn std::error::Error + Send + Sync>;
#[allow(unused)]
type Context<'a> = poise::Context<'a, BotData, Error>;

// Path to the bot database
// TODO: Make this a config option
pub static SQLITE_DB_PATH: &str = "data/protobot.sqlite3";

// Release codename.
// Set on `main` early in development for each major or minor release.
pub static CODENAME: &str = include_str!("../CODENAME");

// Custom data to pass to command functions
pub struct BotData {
    pub db: Arc<Mutex<Connection>>,
}

/// Builds the version label shown in the bot status and `/about`.
/// Preview builds show the next minor version, since `CODENAME` is set early for it.
/// Builds without a commit, like a local `cargo run`, count as dev builds.
fn version_label(instance: Option<&str>, rev: Option<&str>) -> String {
    match (instance, rev) {
        (Some("preview"), Some(rev)) => {
            let minor = env!("CARGO_PKG_VERSION_MINOR")
                .parse::<u64>()
                .unwrap_or_default();
            format!(
                "Preview v{}.{}-{rev}",
                env!("CARGO_PKG_VERSION_MAJOR"),
                minor + 1
            )
        }
        (Some("dev"), Some(rev)) => format!("Dev-{rev}"),
        (_, None) => "Dev".to_string(),
        _ => format!("v{}", env!("CARGO_PKG_VERSION")),
    }
}

/// Returns the version label for this running instance.
#[must_use]
pub fn current_version_label() -> String {
    let instance = std::env::var("PROTOBOT_ENV").ok();
    version_label(instance.as_deref(), option_env!("PROTOBOT_GIT_REV"))
}

/// Sets up stdout and rolling JSON file logging.
/// The returned guard must stay alive for file logs to be written.
fn init_logging() -> tracing_appender::non_blocking::WorkerGuard {
    // Create logs directory
    create_dir_all("logs").expect("Failed to create logging directory!");

    // Set up logging
    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::HOURLY)
        .filename_prefix("protobot")
        .filename_suffix("log")
        .build("logs/")
        .expect("Failed to create logfile appender!");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let stdout_logger = tracing_subscriber::fmt::layer()
        .compact()
        .with_filter(LevelFilter::INFO);
    let file_logger = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .json()
        .with_filter(LevelFilter::INFO);
    tracing_subscriber::registry()
        .with(stdout_logger)
        .with(file_logger)
        .init();

    guard
}

#[tokio::main]
async fn main() {
    // Keep the non-blocking background logging thread alive until `main` returns
    let _guard = init_logging();

    // Say hi :)
    info!("Hello, ProtoBot here!");

    // Load variables from .env file
    dotenvy::dotenv().ok();

    // Initialize database connection
    let mut db = match Connection::open(SQLITE_DB_PATH) {
        Ok(c) => c,
        Err(e) => {
            error!(?e, "Failed to connect to SQLite database (Hint: Make sure the `data/` directory exists)");
            panic!("DB connect failed");
        }
    };

    if let Err(e) = db::migrate(&mut db) {
        error!(?e, "Database migration failed");
        panic!("DB migration failed");
    }

    // Add database to bot data
    let data = BotData {
        db: Arc::new(Mutex::new(db)),
    };

    // Database clone for Secret Santa drawings
    let draw_db = data.db.clone();

    info!("Database ready");

    // Load bot token from environment variables
    let token = env::var("DISCORD_TOKEN").expect("missing DISCORD_TOKEN");

    // Set bot intents
    let intents =
        serenity::GatewayIntents::non_privileged() | serenity::GatewayIntents::MESSAGE_CONTENT;

    // Build the framework for the bot
    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![
                commands::age(),
                commands::help(),
                commands::ping(),
                commands::about(),
                commands::register(),
                commands::based(),
                commands::correct(),
                commands::kick(),
                commands::nice(),
                commands::score(),
                commands::strange(),
                commands::tex(),
                commands::what(),
                santa::santa_create(),
                santa::santa_set_time(),
                santa::santa_info(),
                santa::santa_delete(),
                santa::santa_register(),
                santa::santa_list(),
                santa::santa_unregister(),
                santa::santa_shuffle(),
                santa::santa_my_giftee(),
                santa::santa_set_details(),
                santa::santa_set_role(),
                santa::santa_clear_role(),
            ],
            prefix_options: poise::PrefixFrameworkOptions {
                prefix: Some("!".into()),
                additional_prefixes: vec![
                    poise::Prefix::Literal("hey protobot,"),
                    poise::Prefix::Literal("hey protobot"),
                    poise::Prefix::Literal("hey, protobot"),
                    poise::Prefix::Literal("hey, protobot,"),
                ],
                ..Default::default()
            },
            event_handler: |ctx, event, framework, data| {
                Box::pin(event_handler(ctx, event, framework, data))
            },
            ..Default::default()
        })
        .setup(|ctx, _ready, framework| {
            Box::pin(async move {
                // Register bot commands
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;

                // Start timer for Secret Santa drawings
                tokio::spawn(santa::santa_scheduler(ctx.http.clone(), draw_db));

                Ok(data)
            })
        })
        .build();
    debug!("Framework building done");

    // Build client from framework
    let client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await;
    debug!("Client creation done!");

    // Build and run the framework
    client
        .expect("Failed to create Discord client")
        .start()
        .await
        .expect("Discord client stopped with an error");
    debug!("Client stopped.");
}

/// Matches "I'm", "Im" or "I am" and captures what follows, up to punctuation or a newline.
static DAD_JOKE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b|^)(?:i['´`‘’]?m|i am)\b(.+?)(?:[\n.,;!?]|$)")
        .expect("dad joke regex is valid")
});

/// Matches links, including ones wrapped in <> to hide the embed.
static LINK_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<?https?://\S+").expect("link regex is valid"));

/// Finds what follows "I'm" in a message, for a dad joke.
/// Links are removed first, so "im" inside a URL doesn't count.
fn dad_joke_target(content: &str) -> Option<String> {
    let without_links = LINK_REGEX.replace_all(content, " ");
    let caps = DAD_JOKE_REGEX.captures(&without_links)?;
    let target = caps.get(1)?.as_str().trim();
    (!target.is_empty()).then(|| target.to_string())
}

async fn event_handler(
    ctx: &serenity::Context,
    event: &serenity::FullEvent,
    _framework: poise::FrameworkContext<'_, BotData, Error>,
    _data: &BotData,
) -> Result<(), Error> {
    match event {
        serenity::FullEvent::Ready { data_about_bot, .. } => {
            info!(
                "Successfully authenticated to Discord as {}",
                data_about_bot.user.name
            );

            // Set Discord status for the bot
            let version = current_version_label();
            let bot_status_message = format!("ProtoBot {version}: {}!", CODENAME.trim());
            ctx.set_activity(Some(ActivityData::custom(&bot_status_message)));
            info!(%version, status = %bot_status_message, "Set bot status");
        }
        serenity::FullEvent::Message { new_message } => {
            // Tell the bot to ignore its own messages (to prevent loops)
            if new_message.author == **ctx.cache.current_user() {
                debug!("Ignoring message sent by self");
                return Ok(());
            }

            // Hi x, I'm dad!
            // Dad jokes have a 1 in dad_joke_chance chance of occurring, with a 100% chance on
            // Father's day
            let dad_joke_chance = match holidays::current_holiday() {
                Some(holidays::Holiday::FathersDay) => 1,
                _ => 10,
            };

            let mut dad_joke_rng = SmallRng::from_entropy();
            if dad_joke_rng.gen_range(1..=dad_joke_chance) == 1 {
                if let Some(target) = dad_joke_target(&new_message.content) {
                    info!(
                        guild_id = ?new_message.guild_id,
                        channel_id = %new_message.channel_id,
                        message_id = %new_message.id,
                        "Replying with a dad joke"
                    );
                    if target.eq_ignore_ascii_case("dad") {
                        new_message.reply(ctx, "Whatever you say, champ 😉").await?;
                    } else {
                        new_message
                            .reply(ctx, format!("Hi {target}, I'm dad!"))
                            .await?;
                    }
                }
            }

            // Happy birthday messages
            if new_message
                .content
                .to_lowercase()
                .contains("happy birthday")
            {
                for user in &new_message.mentions {
                    info!("Wishing happy birthday to {} ({})", user.name, user.id);
                    new_message
                        .channel_id
                        .say(&ctx.http, format!("Happy birthday <@{}>! 🎈🎉🎂", user.id))
                        .await?;
                }
            }

            // Thanks ProtoBot
            if new_message
                .content
                .to_lowercase()
                .contains("thanks protobot")
            {
                new_message.reply(&ctx.http, "Happy to help.").await?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_label_production() {
        assert_eq!(
            version_label(None, Some("cafebabe")),
            format!("v{}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn version_label_preview_shows_next_minor() {
        let minor: u64 = env!("CARGO_PKG_VERSION_MINOR").parse().unwrap();
        let expected = format!(
            "Preview v{}.{}-deadbeef",
            env!("CARGO_PKG_VERSION_MAJOR"),
            minor + 1
        );

        assert_eq!(version_label(Some("preview"), Some("deadbeef")), expected);
    }

    #[test]
    fn version_label_dev_with_rev() {
        assert_eq!(version_label(Some("dev"), Some("c0ffee")), "Dev-c0ffee");
    }

    #[test]
    fn version_label_dev_without_rev() {
        assert_eq!(version_label(Some("preview"), None), "Dev");
    }

    #[test]
    fn dad_joke_plain() {
        assert_eq!(dad_joke_target("I'm hungry"), Some("hungry".to_string()));
    }

    #[test]
    fn dad_joke_stops_at_punctuation() {
        assert_eq!(dad_joke_target("I'm tired, bye"), Some("tired".to_string()));
    }

    #[test]
    fn dad_joke_ignores_links() {
        assert_eq!(
            dad_joke_target("https://tenor.com/view/im-fine-gif-123"),
            None
        );
    }

    #[test]
    fn dad_joke_ignores_hidden_embed_links() {
        assert_eq!(dad_joke_target("<https://example.com/im/test>"), None);
    }

    #[test]
    fn dad_joke_after_link() {
        assert_eq!(
            dad_joke_target("look https://x.com/im-here I'm tired"),
            Some("tired".to_string())
        );
    }

    #[test]
    fn dad_joke_ignores_im_inside_words() {
        assert_eq!(dad_joke_target("time to go"), None);
    }
}
