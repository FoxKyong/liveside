//! Changes to channels' third-party emotes as they happen.
//!
//! 7TV and BetterTTV each keep a WebSocket that says when an emote is added
//! to a channel, taken away or renamed, so a streamer's new emote works in
//! chat at once rather than after the next join. FrankerFaceZ is left out:
//! its socket is old and undocumented, and its sets change seldom.
//!
//! One connection per provider serves every open channel. A connection that
//! drops is opened again after a growing wait, and says so with
//! [`Live::Missed`], since changes made meanwhile were not heard.
//!
//! 7TV's shapes come from its EventAPI documentation and were checked
//! against live channels on 2026-12-09: renames, additions, removals and a
//! channel switching sets as they happened, and subscriptions
//! acknowledged. BetterTTV documents nothing; the same day an
//! `emote_create` was seen as read here (its `user` is who made the
//! emote, not who added it, so no one is named), while `emote_update` and
//! `emote_delete` are read as other clients read them, not yet as seen.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use liveside_proto::model::{EmoteProvider, EmoteRef};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as Frame;

use crate::emotes::{BttvEmote, SevenTvEmote, SevenTvIds};

const SEVENTV_URL: &str = "wss://events.7tv.io/v3";
const BTTV_URL: &str = "wss://sockets.betterttv.net/ws";

/// The longest wait before trying a dropped connection again.
const MOST_PATIENCE: Duration = Duration::from_secs(5 * 60);

/// How often BetterTTV's connection is asked whether it is still there: it
/// says nothing by itself while nothing changes.
const BTTV_PING: Duration = Duration::from_secs(60);

/// How long opening a connection may take before it counts as failed.
const CONNECT_PATIENCE: Duration = Duration::from_secs(20);

/// What the engine asks for.
#[derive(Debug, Clone)]
pub enum Watch {
    /// Follow this channel (its Twitch id), with what 7TV calls it. Sent
    /// again with new ids when its 7TV set changes.
    Channel {
        channel: String,
        seventv: Option<SevenTvIds>,
    },
    /// The channel was left.
    Leave { channel: String },
}

/// What the providers said.
#[derive(Debug, Clone, PartialEq)]
pub enum Live {
    /// One emote of a channel changed.
    Changed(Change),
    /// The channel uses another 7TV set now: its emotes are to be fetched
    /// again.
    Switched { channel: String },
    /// The connection to this provider was lost for a while, so changes
    /// may have been missed: every channel's emotes are to be fetched
    /// again.
    Missed { provider: EmoteProvider },
}

/// An emote added, taken away or renamed in one channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// The channel's Twitch id.
    pub channel: String,
    pub what: What,
    /// Who made the change, by the name the provider shows, when it says.
    pub by: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Added(EmoteRef),
    Removed(EmoteRef),
    /// The same emote (same id) under a new code, or with new flags.
    Renamed {
        old: EmoteRef,
        new: EmoteRef,
    },
}

/// Follows the channels `watch` names until it closes, telling `out` what
/// changes.
pub async fn run(mut watch: mpsc::UnboundedReceiver<Watch>, out: mpsc::Sender<Live>) {
    // Unbounded, here and from the engine: orders are few and small, and
    // the engine must never wait for a connection that is slow to open.
    let (seventv_in, seventv) = mpsc::unbounded_channel();
    let (bttv_in, bttv) = mpsc::unbounded_channel();
    let seventv = tokio::spawn(follow(SevenTv::default(), seventv, out.clone()));
    let bttv = tokio::spawn(follow(Bttv::default(), bttv, out));
    while let Some(order) = watch.recv().await {
        if seventv_in.send(order.clone()).is_err() || bttv_in.send(order).is_err() {
            break;
        }
    }
    drop((seventv_in, bttv_in));
    let _ = tokio::join!(seventv, bttv);
}

/// One provider's protocol, over the loop in [`follow`].
trait Provider: Send + 'static {
    const URL: &'static str;
    const PROVIDER: EmoteProvider;
    /// Takes the order in; gives what to send if connected now.
    fn order(&mut self, order: Watch) -> Vec<String>;
    /// What to send on a fresh connection.
    fn everything(&self) -> Vec<String>;
    /// Whether any channel is followed: with none, no connection is kept.
    fn wanted(&self) -> bool;
    /// Reads one message from the provider.
    fn read(&mut self, text: &str) -> Heard;
    /// How long silence means the connection is dead, as far as known.
    fn patience(&self) -> Option<Duration>;
}

/// What one message meant.
#[derive(Debug, Default, PartialEq)]
struct Heard {
    live: Vec<Live>,
    /// The provider asked to be left: try again after at least this long.
    end: Option<Duration>,
}

/// Keeps one provider's connection while any channel is followed.
async fn follow<P: Provider>(
    mut provider: P,
    mut orders: mpsc::UnboundedReceiver<Watch>,
    out: mpsc::Sender<Live>,
) {
    let mut wait = Duration::from_secs(1);
    let mut connected_before = false;
    loop {
        // Nothing to follow: no connection, until there is.
        while !provider.wanted() {
            match orders.recv().await {
                Some(order) => {
                    provider.order(order);
                }
                None => return,
            }
        }
        let socket =
            match tokio::time::timeout(CONNECT_PATIENCE, tokio_tungstenite::connect_async(P::URL))
                .await
            {
                Ok(Ok((socket, _))) => Some(socket),
                _ => None,
            };
        let mut not_before = None;
        if let Some(mut socket) = socket {
            if connected_before
                && out
                    .send(Live::Missed {
                        provider: P::PROVIDER,
                    })
                    .await
                    .is_err()
            {
                return;
            }
            connected_before = true;
            let mut sent = true;
            for text in provider.everything() {
                sent &= socket.send(Frame::text(text)).await.is_ok();
            }
            let mut last_heard = Instant::now();
            let mut ping = tokio::time::interval_at(Instant::now() + BTTV_PING, BTTV_PING);
            while sent {
                let deadline = provider.patience().map(|patience| last_heard + patience);
                tokio::select! {
                    frame = socket.next() => {
                        let text = match frame {
                            Some(Ok(Frame::Text(text))) => text,
                            Some(Ok(Frame::Close(_))) | Some(Err(_)) | None => break,
                            Some(Ok(_)) => {
                                last_heard = Instant::now();
                                continue;
                            }
                        };
                        last_heard = Instant::now();
                        // Something was heard: the connection works, and a
                        // later drop starts waiting afresh.
                        wait = Duration::from_secs(1);
                        let heard = provider.read(&text);
                        for live in heard.live {
                            if out.send(live).await.is_err() {
                                return;
                            }
                        }
                        if let Some(end) = heard.end {
                            not_before = Some(end);
                            break;
                        }
                    }
                    order = orders.recv() => match order {
                        Some(order) => {
                            for text in provider.order(order) {
                                sent &= socket.send(Frame::text(text)).await.is_ok();
                            }
                            if !provider.wanted() {
                                let _ = socket.close(None).await;
                                break;
                            }
                        }
                        None => {
                            let _ = socket.close(None).await;
                            return;
                        }
                    },
                    _ = ping.tick(), if P::PROVIDER == EmoteProvider::Bttv => {
                        sent &= socket.send(Frame::Ping(Vec::new().into())).await.is_ok();
                    }
                    () = sleep_until(deadline) => break,
                }
            }
            if !provider.wanted() {
                connected_before = false;
                continue;
            }
        }
        // Wait before trying again, still taking orders meanwhile.
        let pause = not_before.map_or(wait, |end| end.max(wait));
        wait = (wait * 2).min(MOST_PATIENCE);
        let until = Instant::now() + pause;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(until) => break,
                order = orders.recv() => match order {
                    Some(order) => {
                        provider.order(order);
                    }
                    None => return,
                },
            }
        }
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

// --- 7TV ---

/// 7TV's EventAPI: a subscription per emote set and per account, each once
/// however many channels share it (a second one ends the connection).
#[derive(Default)]
struct SevenTv {
    /// Each channel's ids.
    channels: HashMap<String, SevenTvIds>,
    /// Milliseconds between the server's heartbeats, once it said.
    heartbeat: Option<u64>,
}

impl SevenTv {
    fn sets(&self) -> HashSet<&str> {
        self.channels
            .values()
            .map(|ids| ids.emote_set.as_str())
            .collect()
    }

    fn users(&self) -> HashSet<&str> {
        self.channels
            .values()
            .filter_map(|ids| ids.user.as_deref())
            .collect()
    }

    fn channels_of_set(&self, set: &str) -> Vec<String> {
        self.channels
            .iter()
            .filter(|(_, ids)| ids.emote_set == set)
            .map(|(channel, _)| channel.clone())
            .collect()
    }

    fn channels_of_user(&self, user: &str) -> Vec<String> {
        self.channels
            .iter()
            .filter(|(_, ids)| ids.user.as_deref() == Some(user))
            .map(|(channel, _)| channel.clone())
            .collect()
    }
}

fn seventv_message(op: u8, kind: &str, id: &str) -> String {
    json!({"op": op, "d": {"type": kind, "condition": {"object_id": id}}}).to_string()
}

/// The difference between two sets of ids, as subscribe and unsubscribe
/// messages.
fn seventv_difference(kind: &str, before: &HashSet<&str>, after: &HashSet<&str>) -> Vec<String> {
    let mut sent: Vec<String> = before
        .difference(after)
        .map(|id| seventv_message(36, kind, id))
        .collect();
    sent.extend(
        after
            .difference(before)
            .map(|id| seventv_message(35, kind, id)),
    );
    sent
}

impl Provider for SevenTv {
    const URL: &'static str = SEVENTV_URL;
    const PROVIDER: EmoteProvider = EmoteProvider::SevenTv;

    fn order(&mut self, order: Watch) -> Vec<String> {
        let sets_before: HashSet<String> = self.sets().into_iter().map(str::to_owned).collect();
        let users_before: HashSet<String> = self.users().into_iter().map(str::to_owned).collect();
        match order {
            Watch::Channel {
                channel,
                seventv: Some(ids),
            } => {
                self.channels.insert(channel, ids);
            }
            Watch::Channel {
                channel,
                seventv: None,
            }
            | Watch::Leave { channel } => {
                self.channels.remove(&channel);
            }
        }
        let sets_before = sets_before.iter().map(String::as_str).collect();
        let users_before = users_before.iter().map(String::as_str).collect();
        let mut sent = seventv_difference("emote_set.update", &sets_before, &self.sets());
        sent.extend(seventv_difference(
            "user.update",
            &users_before,
            &self.users(),
        ));
        sent
    }

    fn everything(&self) -> Vec<String> {
        let none = HashSet::new();
        let mut sent = seventv_difference("emote_set.update", &none, &self.sets());
        sent.extend(seventv_difference("user.update", &none, &self.users()));
        sent
    }

    fn wanted(&self) -> bool {
        !self.channels.is_empty()
    }

    fn read(&mut self, text: &str) -> Heard {
        let Ok(message) = serde_json::from_str::<SevenTvMessage>(text) else {
            return Heard::default();
        };
        match message.op {
            // Hello: how often the heartbeat comes.
            1 => {
                self.heartbeat = message.d.get("heartbeat_interval").and_then(Value::as_u64);
                Heard::default()
            }
            // Dispatch.
            0 => {
                let Ok(dispatch) = serde_json::from_value::<SevenTvDispatch>(message.d) else {
                    return Heard::default();
                };
                Heard {
                    live: self.dispatch(dispatch),
                    end: None,
                }
            }
            // Reconnect, or end of stream: 4007 (maintenance) asks for at
            // least five minutes; the rest can be tried again soon.
            4 => Heard {
                live: Vec::new(),
                end: Some(Duration::ZERO),
            },
            7 => {
                let code = message.d.get("code").and_then(Value::as_u64);
                Heard {
                    live: Vec::new(),
                    end: Some(if code == Some(4007) {
                        MOST_PATIENCE
                    } else {
                        Duration::ZERO
                    }),
                }
            }
            // Heartbeat, ack, error: nothing to do.
            _ => Heard::default(),
        }
    }

    fn patience(&self) -> Option<Duration> {
        // Three missed heartbeats, as the documentation says; before the
        // hello, a minute.
        Some(
            self.heartbeat
                .map_or(Duration::from_secs(60), |ms| Duration::from_millis(ms * 3)),
        )
    }
}

impl SevenTv {
    fn dispatch(&self, dispatch: SevenTvDispatch) -> Vec<Live> {
        let body = dispatch.body;
        match dispatch.kind.as_str() {
            "emote_set.update" => {
                let by = body.actor.and_then(|actor| actor.display_name);
                let mut whats = Vec::new();
                let emote = |value: Option<Value>| {
                    value
                        .and_then(|value| serde_json::from_value::<SevenTvEmote>(value).ok())
                        .map(SevenTvEmote::into_ref)
                };
                for field in body.pushed.into_iter().filter(|f| f.key == "emotes") {
                    whats.extend(emote(field.value).map(What::Added));
                }
                for field in body.pulled.into_iter().filter(|f| f.key == "emotes") {
                    whats.extend(emote(field.old_value).map(What::Removed));
                }
                for field in body.updated.into_iter().filter(|f| f.key == "emotes") {
                    if let (Some(old), Some(new)) = (emote(field.old_value), emote(field.value)) {
                        whats.push(What::Renamed { old, new });
                    }
                }
                let mut live = Vec::new();
                for channel in self.channels_of_set(&body.id) {
                    for what in &whats {
                        live.push(Live::Changed(Change {
                            channel: channel.clone(),
                            what: what.clone(),
                            by: by.clone(),
                        }));
                    }
                }
                live
            }
            // An account changes for many reasons; only another active set
            // matters here, and it is named somewhere among the changes.
            "user.update" if mentions_emote_set(&body.updated) => self
                .channels_of_user(&body.id)
                .into_iter()
                .map(|channel| Live::Switched { channel })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Whether a change to an account touches its emote set, at any depth.
fn mentions_emote_set(fields: &[SevenTvField]) -> bool {
    fields.iter().any(|field| {
        field.key.starts_with("emote_set")
            || match &field.value {
                Some(Value::Array(nested)) => {
                    let nested: Vec<SevenTvField> = nested
                        .iter()
                        .filter_map(|value| serde_json::from_value(value.clone()).ok())
                        .collect();
                    mentions_emote_set(&nested)
                }
                _ => false,
            }
    })
}

#[derive(Deserialize)]
struct SevenTvMessage {
    op: u8,
    #[serde(default)]
    d: Value,
}

#[derive(Deserialize)]
struct SevenTvDispatch {
    #[serde(rename = "type")]
    kind: String,
    body: SevenTvBody,
}

#[derive(Deserialize)]
struct SevenTvBody {
    id: String,
    #[serde(default)]
    actor: Option<SevenTvActor>,
    #[serde(default)]
    pushed: Vec<SevenTvField>,
    #[serde(default)]
    pulled: Vec<SevenTvField>,
    #[serde(default)]
    updated: Vec<SevenTvField>,
}

#[derive(Deserialize)]
struct SevenTvActor {
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct SevenTvField {
    key: String,
    #[serde(default)]
    old_value: Option<Value>,
    #[serde(default)]
    value: Option<Value>,
}

// --- BetterTTV ---

/// BetterTTV's socket: a channel is joined by name, `twitch:<id>`.
#[derive(Default)]
struct Bttv {
    channels: HashSet<String>,
}

fn bttv_message(name: &str, channel: &str) -> String {
    json!({"name": name, "data": {"name": format!("twitch:{channel}")}}).to_string()
}

impl Provider for Bttv {
    const URL: &'static str = BTTV_URL;
    const PROVIDER: EmoteProvider = EmoteProvider::Bttv;

    fn order(&mut self, order: Watch) -> Vec<String> {
        match order {
            Watch::Channel { channel, .. } => {
                if self.channels.insert(channel.clone()) {
                    return vec![bttv_message("join_channel", &channel)];
                }
            }
            Watch::Leave { channel } => {
                if self.channels.remove(&channel) {
                    return vec![bttv_message("part_channel", &channel)];
                }
            }
        }
        Vec::new()
    }

    fn everything(&self) -> Vec<String> {
        self.channels
            .iter()
            .map(|channel| bttv_message("join_channel", channel))
            .collect()
    }

    fn wanted(&self) -> bool {
        !self.channels.is_empty()
    }

    fn read(&mut self, text: &str) -> Heard {
        let Ok(message) = serde_json::from_str::<BttvMessage>(text) else {
            return Heard::default();
        };
        let data = message.data;
        let Some(channel) = data
            .channel
            .as_deref()
            .and_then(|channel| channel.strip_prefix("twitch:"))
            .filter(|channel| self.channels.contains(*channel))
            .map(str::to_owned)
        else {
            return Heard::default();
        };
        let what = match message.name.as_str() {
            "emote_create" => data
                .emote
                .and_then(|emote| serde_json::from_value::<BttvEmote>(emote).ok())
                .map(|emote| What::Added(emote.into_ref())),
            // An update carries only the id and the new code: the rest is
            // the engine's to keep from what it had.
            "emote_update" => data.emote.and_then(|emote| {
                let id = emote.get("id")?.as_str()?.to_owned();
                let code = emote.get("code")?.as_str()?.to_owned();
                let new = EmoteRef {
                    provider: EmoteProvider::Bttv,
                    id: id.clone(),
                    code,
                    animated: false,
                    zero_width: false,
                };
                let old = EmoteRef {
                    code: String::new(),
                    ..new.clone()
                };
                Some(What::Renamed { old, new })
            }),
            "emote_delete" => data.emote_id.map(|id| {
                What::Removed(EmoteRef {
                    provider: EmoteProvider::Bttv,
                    id,
                    code: String::new(),
                    animated: false,
                    zero_width: false,
                })
            }),
            _ => None,
        };
        Heard {
            live: what
                .map(|what| {
                    Live::Changed(Change {
                        channel,
                        what,
                        by: None,
                    })
                })
                .into_iter()
                .collect(),
            end: None,
        }
    }

    fn patience(&self) -> Option<Duration> {
        // Asked every minute; two answers missed, and it is gone.
        Some(BTTV_PING * 2 + Duration::from_secs(30))
    }
}

#[derive(Deserialize)]
struct BttvMessage {
    name: String,
    #[serde(default)]
    data: BttvData,
}

#[derive(Deserialize, Default)]
struct BttvData {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    emote: Option<Value>,
    #[serde(default, rename = "emoteId")]
    emote_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(set: &str, user: Option<&str>) -> Option<SevenTvIds> {
        Some(SevenTvIds {
            emote_set: set.to_owned(),
            user: user.map(str::to_owned),
        })
    }

    fn watch(channel: &str, seventv: Option<SevenTvIds>) -> Watch {
        Watch::Channel {
            channel: channel.to_owned(),
            seventv,
        }
    }

    fn leave(channel: &str) -> Watch {
        Watch::Leave {
            channel: channel.to_owned(),
        }
    }

    /// An emote as 7TV's events carry it, trimmed to what is read.
    fn seventv_emote(id: &str, name: &str, animated: bool) -> Value {
        json!({
            "id": id, "name": name, "flags": 0, "timestamp": 1667331254000_u64,
            "data": {"id": id, "name": name, "flags": 0, "animated": animated,
                     "host": {"url": format!("//cdn.7tv.app/emote/{id}")}}
        })
    }

    fn dispatch(kind: &str, id: &str, changes: Value) -> String {
        let mut body = json!({
            "id": id, "kind": 3,
            "actor": {"id": "ACTOR", "username": "brightmaple", "display_name": "BrightMaple"}
        });
        for (key, value) in changes.as_object().unwrap() {
            body[key] = value.clone();
        }
        json!({"op": 0, "t": 1796853600000_u64, "d": {"type": kind, "body": body}}).to_string()
    }

    fn sent(messages: Vec<String>) -> Vec<(u64, String, String)> {
        let mut seen: Vec<(u64, String, String)> = messages
            .iter()
            .map(|text| {
                let value: Value = serde_json::from_str(text).unwrap();
                (
                    value["op"].as_u64().unwrap(),
                    value["d"]["type"].as_str().unwrap().to_owned(),
                    value["d"]["condition"]["object_id"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            })
            .collect();
        seen.sort();
        seen
    }

    fn one(op: u64, kind: &str, id: &str) -> (u64, String, String) {
        (op, kind.to_owned(), id.to_owned())
    }

    #[test]
    fn seventv_subscribes_to_a_shared_set_once() {
        let mut seventv = SevenTv::default();
        assert_eq!(
            sent(seventv.order(watch("1", ids("SET", Some("USER1"))))),
            [
                one(35, "emote_set.update", "SET"),
                one(35, "user.update", "USER1")
            ]
        );
        // A second channel on the same set: a second subscription to it
        // would end the connection.
        assert_eq!(
            sent(seventv.order(watch("2", ids("SET", None)))),
            Vec::<(u64, String, String)>::new()
        );
        assert_eq!(
            sent(seventv.everything()),
            [
                one(35, "emote_set.update", "SET"),
                one(35, "user.update", "USER1")
            ]
        );
        assert!(seventv.order(leave("1")).len() == 1);
        assert!(seventv.wanted());
        assert_eq!(
            sent(seventv.order(leave("2"))),
            [one(36, "emote_set.update", "SET")]
        );
        assert!(!seventv.wanted());
        // A channel 7TV does not know is nothing to follow.
        assert!(seventv.order(watch("3", None)).is_empty());
        assert!(!seventv.wanted());
    }

    #[test]
    fn seventv_follows_a_channel_to_its_new_set() {
        let mut seventv = SevenTv::default();
        seventv.order(watch("1", ids("OLD", Some("USER1"))));
        assert_eq!(
            sent(seventv.order(watch("1", ids("NEW", Some("USER1"))))),
            [
                one(35, "emote_set.update", "NEW"),
                one(36, "emote_set.update", "OLD")
            ]
        );
    }

    #[test]
    fn seventv_changes_are_said_for_every_channel_on_the_set() {
        let mut seventv = SevenTv::default();
        seventv.order(watch("1", ids("SET", None)));
        seventv.order(watch("2", ids("SET", None)));
        seventv.order(watch("3", ids("OTHER", None)));
        let heard = seventv.read(&dispatch(
            "emote_set.update",
            "SET",
            json!({
                "pushed": [{"key": "emotes", "index": 12, "type": "object",
                            "value": seventv_emote("E1", "harborWave", true)}],
                "pulled": [{"key": "emotes", "index": 3, "type": "object",
                            "old_value": seventv_emote("E2", "quietNod", false)}],
                "updated": [{"key": "emotes", "index": 77, "type": "object",
                             "old_value": seventv_emote("E3", "Meow", true),
                             "value": seventv_emote("E3", "meow", true)}]
            }),
        ));
        assert_eq!(heard.end, None);
        let mut changes: Vec<Change> = heard
            .live
            .into_iter()
            .map(|live| match live {
                Live::Changed(change) => change,
                other => panic!("{other:?}"),
            })
            .collect();
        changes.sort_by(|a, b| a.channel.cmp(&b.channel));
        assert_eq!(changes.len(), 6);
        assert!(changes.iter().all(|change| change.channel != "3"));
        assert!(
            changes
                .iter()
                .all(|c| c.by.as_deref() == Some("BrightMaple"))
        );
        let added = changes
            .iter()
            .find_map(|c| match &c.what {
                What::Added(emote) => Some(emote),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            (
                added.provider,
                added.id.as_str(),
                added.code.as_str(),
                added.animated
            ),
            (EmoteProvider::SevenTv, "E1", "harborWave", true)
        );
        assert!(changes.iter().any(|c| matches!(&c.what,
            What::Removed(emote) if emote.id == "E2" && emote.code == "quietNod")));
        assert!(changes.iter().any(|c| matches!(&c.what,
            What::Renamed { old, new } if old.code == "Meow" && new.code == "meow" && new.id == "E3")));
    }

    #[test]
    fn seventv_says_when_a_channel_switches_sets() {
        let mut seventv = SevenTv::default();
        seventv.order(watch("1", ids("SET", Some("USER1"))));
        // The active set sits in the account's connections, one level down.
        let switched = dispatch(
            "user.update",
            "USER1",
            json!({"updated": [{"key": "connections", "index": 0, "value": [
                {"key": "emote_set", "old_value": {"id": "SET"}, "value": {"id": "NEW"}}
            ]}]}),
        );
        assert_eq!(
            seventv.read(&switched).live,
            [Live::Switched {
                channel: "1".to_owned()
            }]
        );
        // A new picture is nothing to do with emotes.
        let other = dispatch(
            "user.update",
            "USER1",
            json!({"updated": [{"key": "avatar_url", "old_value": "a", "value": "b"}]}),
        );
        assert!(seventv.read(&other).live.is_empty());
    }

    #[test]
    fn seventv_hello_sets_patience_and_ends_say_how_long_to_wait() {
        let mut seventv = SevenTv::default();
        assert_eq!(seventv.patience(), Some(Duration::from_secs(60)));
        seventv.read(r#"{"op":1,"d":{"heartbeat_interval":25000,"session_id":"S","subscription_limit":500}}"#);
        assert_eq!(seventv.patience(), Some(Duration::from_secs(75)));
        assert_eq!(
            seventv.read(r#"{"op":2,"d":{"count":1}}"#),
            Heard::default()
        );
        assert_eq!(seventv.read(r#"{"op":4,"d":{}}"#).end, Some(Duration::ZERO));
        assert_eq!(
            seventv
                .read(r#"{"op":7,"d":{"code":4007,"message":"maintenance"}}"#)
                .end,
            Some(MOST_PATIENCE)
        );
        assert_eq!(
            seventv.read(r#"{"op":7,"d":{"code":4000}}"#).end,
            Some(Duration::ZERO)
        );
        assert_eq!(seventv.read("not json"), Heard::default());
    }

    #[test]
    fn bttv_joins_and_parts_each_channel_once() {
        let mut bttv = Bttv::default();
        let joined = bttv.order(watch("1", None));
        assert_eq!(
            joined,
            [r#"{"data":{"name":"twitch:1"},"name":"join_channel"}"#]
        );
        assert!(bttv.order(watch("1", ids("SET", None))).is_empty());
        assert_eq!(bttv.everything(), joined);
        assert_eq!(
            bttv.order(leave("1")),
            [r#"{"data":{"name":"twitch:1"},"name":"part_channel"}"#]
        );
        assert!(bttv.order(leave("1")).is_empty());
        assert!(!bttv.wanted());
    }

    #[test]
    fn bttv_changes_are_read_for_followed_channels_only() {
        let mut bttv = Bttv::default();
        bttv.order(watch("1", None));
        let mut changed = |text: &str| match bttv.read(text).live.as_slice() {
            [Live::Changed(change)] => Some(change.clone()),
            [] => None,
            other => panic!("{other:?}"),
        };
        let added = changed(
            r#"{"name":"emote_create","data":{"channel":"twitch:1","emote":
                {"id":"B1","code":"pineWave","imageType":"gif","animated":true,
                 "user":{"id":"U","name":"pineviewer","displayName":"PineViewer"}}}}"#,
        )
        .unwrap();
        assert_eq!(added.channel, "1");
        assert!(matches!(&added.what,
            What::Added(emote) if emote.provider == EmoteProvider::Bttv
                && emote.id == "B1" && emote.code == "pineWave" && emote.animated));
        let renamed = changed(
            r#"{"name":"emote_update","data":{"channel":"twitch:1","emote":{"id":"B1","code":"pineWave2"}}}"#,
        )
        .unwrap();
        assert!(matches!(&renamed.what,
            What::Renamed { new, .. } if new.id == "B1" && new.code == "pineWave2"));
        let removed =
            changed(r#"{"name":"emote_delete","data":{"channel":"twitch:1","emoteId":"B1"}}"#)
                .unwrap();
        assert!(matches!(&removed.what, What::Removed(emote) if emote.id == "B1"));
        // Another channel, and what BetterTTV says besides emotes.
        assert!(
            changed(r#"{"name":"emote_delete","data":{"channel":"twitch:2","emoteId":"B1"}}"#)
                .is_none()
        );
        assert!(changed(
            r#"{"name":"lookup_user","data":{"name":"quietcorner","providerId":"7","channel":"twitch:1","pro":false}}"#
        )
        .is_none());
    }
}
