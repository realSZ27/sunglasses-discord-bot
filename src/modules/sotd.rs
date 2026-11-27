use chrono::Local;
use regex::Regex;
use serenity::all::{
    ChannelId, Context, GetMessages, Http, Message, MessageId, ReactionType, UserId,
};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

const STICKY_FILE: &str = "config/sticky_message_id.txt";

/// Holds all environment and constant configuration.
#[derive(Clone, Debug)]
pub struct Config {
    pub song_request_channel_id: ChannelId,
    pub song_of_the_day_channel_id: ChannelId,
    pub all_links: bool,
    pub min_id: u64,
    pub spotify_regex: Regex,
    pub requester_regex: Regex,
}

impl Config {
    pub fn new() -> Self {
        Self {
            song_request_channel_id: ChannelId::new(
                env::var("SONG_REQUEST_CHANNEL_ID")
                    .expect("Missing SONG_REQUEST_CHANNEL_ID")
                    .parse()
                    .expect("SONG_REQUEST_CHANNEL_ID must be a u64"),
            ),
            song_of_the_day_channel_id: ChannelId::new(
                env::var("SOTD_CHANNEL_ID")
                    .expect("Missing SOTD_CHANNEL_ID")
                    .parse()
                    .expect("SOTD_CHANNEL_ID must be a u64"),
            ),
            all_links: env::var("ALL_LINKS").is_ok(),
            min_id: 1417932789315014746,
            spotify_regex: Regex::new(r"https?://open\.spotify\.com/track/[^\s?]+").unwrap(),
            requester_regex: Regex::new(r"Requested by <@!?(\d+)>").unwrap(),
        }
    }
}

// ---------------------------------------------------------------------------
// Queue count state
//
// The count is kept incrementally: +links for each new request message, and
// fully recomputed (drift correction) whenever we already have the complete
// channel history in hand (the daily SOTD post, or startup fallback).
// ---------------------------------------------------------------------------

struct QueueState {
    /// Current estimate of unplayed requests.
    count: i64,
    /// (message id, links) for every request counted since the last resync, so
    /// a resync can keep whatever arrived after its snapshot was taken.
    recent: Vec<(MessageId, i64)>,
}

static QUEUE: Mutex<QueueState> = Mutex::new(QueueState {
    count: 0,
    recent: Vec::new(),
});

static STICKY_NOTIFY: Notify = Notify::const_new();

fn queue() -> MutexGuard<'static, QueueState> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn queue_count() -> i64 {
    queue().count.max(0)
}

/// Replace the estimate with a value computed from a snapshot of the request
/// channel whose newest message had id `snapshot_max_id`. Requests counted by
/// the live handler that are newer than the snapshot are added back on top;
/// older ones are already part of the snapshot, so they are dropped.
fn queue_resync(snapshot_count: i64, snapshot_max_id: MessageId) {
    let mut q = queue();
    q.recent.retain(|(id, _)| *id > snapshot_max_id);
    let newer: i64 = q.recent.iter().map(|(_, n)| *n).sum();
    q.count = snapshot_count + newer;
}

/// Cheap and non-blocking. Call whenever the sticky should be refreshed.
pub fn request_sticky_update() {
    STICKY_NOTIFY.notify_one();
}

/// Call from the message handler. Only request messages containing a track
/// link do anything.
pub fn on_request_message(msg: &Message, config: &Config) {
    if msg.channel_id != config.song_request_channel_id || msg.author.bot {
        return;
    }

    let n = config.spotify_regex.find_iter(&msg.content).count() as i64;
    if n > 0 {
        {
            let mut q = queue();
            q.count += n;
            q.recent.push((msg.id, n));
        }
        request_sticky_update();
    }
}

/// Spawn once at startup. The only task that ever touches the sticky, which
/// is what prevents duplicate stickies.
pub fn spawn_sticky_worker(ctx: Context, config: Config) {
    tokio::spawn(async move {
        loop {
            STICKY_NOTIFY.notified().await;

            // Let a burst of messages settle
            tokio::time::sleep(Duration::from_secs(3)).await;

            // Consume the permit left by the burst so it yields one update
            let _ = tokio::time::timeout(Duration::ZERO, STICKY_NOTIFY.notified()).await;

            if let Err(err) = update_queue_sticky(&ctx, &config).await {
                warn!("Failed to update queue sticky: {}", err);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Startup: restore the count without scanning history
// ---------------------------------------------------------------------------

fn parse_sticky_count(content: &str) -> Option<i64> {
    let re = Regex::new(r"\*\*(-?\d+) songs? remain").unwrap();
    re.captures(content)?.get(1)?.as_str().parse().ok()
}

/// Links in request-channel messages newer than `after` (catch-up for
/// requests sent while the bot was offline). Also returns the newest id seen.
async fn count_since(
    ctx: &Context,
    config: &Config,
    after: MessageId,
) -> serenity::Result<(i64, MessageId)> {
    let mut cursor = after;
    let mut total = 0i64;

    loop {
        let batch = config
            .song_request_channel_id
            .messages(ctx.http.clone(), GetMessages::new().after(cursor).limit(100))
            .await?;

        if batch.is_empty() {
            break;
        }

        for msg in &batch {
            if !msg.author.bot {
                total += config.spotify_regex.find_iter(&msg.content).count() as i64;
            }
        }

        cursor = batch.iter().map(|m| m.id).max().unwrap();
    }

    Ok((total, cursor))
}

/// Full recount from channel history. Only used when there is no usable sticky.
async fn full_snapshot(ctx: &Context, config: &Config) -> serenity::Result<(i64, MessageId)> {
    let all_requests = get_all_messages(ctx.as_ref(), config.song_request_channel_id).await?;
    let sotd_messages = get_all_messages(ctx.as_ref(), config.song_of_the_day_channel_id).await?;

    let max_id = all_requests
        .iter()
        .map(|m| m.id)
        .max()
        .unwrap_or(MessageId::new(1));
    let played = collect_links(&sotd_messages, &config.spotify_regex);
    let count = count_unplayed(
        all_requests
            .iter()
            .filter(|m| m.id.get() >= config.min_id),
        &played,
        config,
    );

    Ok((count, max_id))
}

/// Restore the count from the existing sticky message (plus anything requested
/// since); fall back to one full recount if the sticky is missing or unreadable.
pub async fn init_queue_count(ctx: &Context, config: &Config) {
    if let Some(sticky_id) = load_sticky_id() {
        if let Ok(sticky) = config
            .song_request_channel_id
            .message(ctx, sticky_id)
            .await
        {
            if let Some(base) = parse_sticky_count(&sticky.content) {
                match count_since(ctx, config, sticky_id).await {
                    Ok((extra, last_id)) => {
                        queue_resync(base + extra, last_id);
                        info!(
                            "Queue restored from sticky: {} (+{} while offline)",
                            base, extra
                        );
                        return;
                    }
                    Err(err) => warn!("Catch-up count failed: {}", err),
                }
            }
        }
    }

    match full_snapshot(ctx, config).await {
        Ok((count, max_id)) => {
            queue_resync(count, max_id);
            info!("Queue recounted from history: {}", count);
        }
        Err(err) => warn!("Failed to count queue: {}", err),
    }
}

// ---------------------------------------------------------------------------
// Daily post
// ---------------------------------------------------------------------------

pub async fn post_song_of_the_day(ctx: &Context, config: &Config) {
    let http: &Http = ctx.as_ref();

    let all_requests = match get_all_messages(http, config.song_request_channel_id).await {
        Ok(msgs) => msgs,
        Err(err) => {
            warn!("Failed to fetch request channel: {}", err);
            return;
        }
    };

    let sotd_messages = match get_all_messages(http, config.song_of_the_day_channel_id).await {
        Ok(msgs) => msgs,
        Err(err) => {
            warn!("Failed to fetch SOTD channel: {}", err);
            return;
        }
    };

    // Newest request-channel message in this snapshot; used to reconcile with
    // requests the live handler counted while we were fetching.
    let snapshot_max = all_requests
        .iter()
        .map(|m| m.id)
        .max()
        .unwrap_or(MessageId::new(1));

    let requests: Vec<Message> = all_requests
        .into_iter()
        .filter(|msg| msg.id.get() >= config.min_id)
        .collect();

    let mut played = collect_links(&sotd_messages, &config.spotify_regex);

    if let Some((msg, next_song)) = find_next_song(&requests, &sotd_messages, config).await {
        info!("Next song: {}", next_song);
        config
            .song_of_the_day_channel_id
            .say(
                &ctx.http,
                format!(
                    "## SONG OF THE DAY {}\n{}\n-# Requested by <@{}>",
                    Local::now().format("%b %d, %Y"),
                    next_song,
                    msg.author.id
                ),
            )
            .await
            .expect("Failed to post Song of the Day");

        if let Err(err) = msg
            .react(&ctx, ReactionType::Unicode("✅".to_string()))
            .await
        {
            warn!(
                "Failed to react to message \"{}\" (id: {}) with ✅: {}",
                msg.content, msg.id, err
            );
        }

        played.insert(next_song);
    } else {
        warn!("No new song requests found!");
    }

    // Drift correction: we already hold the full history, so recompute the
    // true queue length (distinct unplayed links) instead of trusting the
    // incrementally maintained count.
    let truth = count_unplayed(requests.iter(), &played, config);
    let before = queue_count();
    queue_resync(truth, snapshot_max);
    if before != truth {
        info!("Corrected queue count drift: {} -> {}", before, truth);
    }

    request_sticky_update();
}

pub async fn should_run_sotd(ctx: &Context, config: &Config) -> bool {
    let builder = GetMessages::new().limit(10);
    let messages = config
        .song_of_the_day_channel_id
        .messages(ctx.http.clone(), builder)
        .await
        .unwrap();

    let last_msg_opt = messages.into_iter().find(|m| m.thread.is_none());

    if let Some(last_msg) = last_msg_opt {
        debug!("last top-level message: {}", last_msg.content);
        let last_date = last_msg.timestamp.with_timezone(&Local).date_naive();
        let now = Local::now().date_naive();
        let result = last_date < now; // run if last top-level SOTD was before today
        debug!("last date: {} now: {}", last_date, now);
        result
    } else {
        debug!("no top-level messages found yet");
        true // nothing posted yet, run
    }
}

pub async fn get_all_messages(
    http: &Http,
    channel_id: ChannelId,
) -> serenity::Result<Vec<Message>> {
    let mut all_messages = Vec::new();
    let mut last_id: Option<MessageId> = None;

    loop {
        let mut builder = GetMessages::new().limit(100);
        if let Some(id) = last_id {
            builder = builder.before(id);
        }

        let batch: Vec<Message> = channel_id.messages(http, builder).await?;

        if batch.is_empty() {
            break;
        }

        all_messages.extend(batch.iter().cloned());
        last_id = batch.last().map(|m| m.id);
    }

    Ok(all_messages)
}

// ---------------------------------------------------------------------------
// Round robin selection
// ---------------------------------------------------------------------------

/// Maps each user to the id of the most recent SOTD post of theirs.
/// Uses the "Requested by" line; falls back to matching the link against
/// the request channel for older posts that lack it.
fn last_played_by_user(
    requests: &[Message],
    sotd_messages: &[Message],
    config: &Config,
) -> HashMap<UserId, MessageId> {
    // link -> original requester (oldest request wins)
    let mut link_author: HashMap<String, UserId> = HashMap::new();
    let mut sorted: Vec<&Message> = requests.iter().collect();
    sorted.sort_by_key(|m| m.id);
    for msg in sorted {
        for m in config.spotify_regex.find_iter(&msg.content) {
            link_author
                .entry(m.as_str().to_string())
                .or_insert(msg.author.id);
        }
    }

    let mut last_played: HashMap<UserId, MessageId> = HashMap::new();
    for post in sotd_messages {
        let user = config
            .requester_regex
            .captures(&post.content)
            .and_then(|c| c[1].parse::<u64>().ok())
            .filter(|id| *id != 0)
            .map(UserId::new)
            .or_else(|| {
                config
                    .spotify_regex
                    .find(&post.content)
                    .and_then(|m| link_author.get(m.as_str()).copied())
            });

        if let Some(user) = user {
            last_played
                .entry(user)
                .and_modify(|id| *id = (*id).max(post.id))
                .or_insert(post.id);
        }
    }
    last_played
}

/// Round robin: picks the user whose last SOTD was longest ago (or who has
/// never had one), then returns that user's oldest unplayed request.
pub async fn find_next_song(
    requests: &[Message],
    sotd_messages: &[Message],
    config: &Config,
) -> Option<(Message, String)> {
    let existing_links = collect_links(sotd_messages, &config.spotify_regex);
    let last_played = last_played_by_user(requests, sotd_messages, config);

    // Oldest first, so each user's first candidate is their oldest request
    let mut sorted: Vec<&Message> = requests.iter().filter(|m| !m.author.bot).collect();
    sorted.sort_by_key(|m| m.id);

    let mut claimed: HashSet<String> = HashSet::new(); // dedupe links requested twice
    let mut candidates: HashMap<UserId, (&Message, String)> = HashMap::new();

    for msg in sorted {
        for link_match in config.spotify_regex.find_iter(&msg.content) {
            let link = link_match.as_str().to_string();
            if existing_links.contains(&link) || !claimed.insert(link.clone()) {
                continue;
            }
            candidates.entry(msg.author.id).or_insert((msg, link));
        }
    }

    candidates
        .into_values()
        .min_by_key(|(msg, _)| {
            (
                // never played => lowest possible key => goes first
                last_played
                    .get(&msg.author.id)
                    .copied()
                    .unwrap_or(MessageId::new(1)),
                msg.id, // tie-break: oldest request
            )
        })
        .map(|(msg, link)| (msg.clone(), link))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn collect_links(sotd_messages: &[Message], spotify_re: &Regex) -> HashSet<String> {
    sotd_messages
        .iter()
        .flat_map(|msg| {
            spotify_re
                .find_iter(&msg.content)
                .map(|m| m.as_str().to_string())
        })
        .collect()
}

/// Number of distinct track links requested by humans that are not in `played`.
fn count_unplayed<'a>(
    requests: impl Iterator<Item = &'a Message>,
    played: &HashSet<String>,
    config: &Config,
) -> i64 {
    let mut unplayed: HashSet<&str> = HashSet::new();
    for msg in requests.filter(|m| !m.author.bot) {
        for m in config.spotify_regex.find_iter(&msg.content) {
            if !played.contains(m.as_str()) {
                unplayed.insert(m.as_str());
            }
        }
    }
    unplayed.len() as i64
}

// ---------------------------------------------------------------------------
// Sticky message
// ---------------------------------------------------------------------------

fn load_sticky_id() -> Option<MessageId> {
    let text = fs::read_to_string(STICKY_FILE).ok()?;
    let id = text.trim().parse::<u64>().ok()?;
    Some(MessageId::new(id))
}

fn save_sticky_id(id: MessageId) {
    if let Some(parent) = Path::new(STICKY_FILE).parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            warn!("Failed to create config directory: {}", err);
            return;
        }
    }

    if let Err(err) = fs::write(STICKY_FILE, id.get().to_string()) {
        warn!("Failed to save sticky ID: {}", err);
    }
}

/// Reposts the sticky at the bottom of the request channel. No history
/// fetching: the count comes from in-memory state. Sends the new message
/// before deleting the old one so the channel is never without a sticky.
pub async fn update_queue_sticky(ctx: &Context, config: &Config) -> serenity::Result<()> {
    let content = format!("📻 **{} songs remain in the queue.**", queue_count());

    let old_id = load_sticky_id();

    let new_message = config
        .song_request_channel_id
        .say(&ctx.http, content)
        .await?;
    save_sticky_id(new_message.id);

    if let Some(old_id) = old_id {
        let _ = config
            .song_request_channel_id
            .delete_message(&ctx.http, old_id)
            .await;
    }

    Ok(())
}