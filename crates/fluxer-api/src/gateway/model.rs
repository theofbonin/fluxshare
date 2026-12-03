//! Cached gateway state built from READY / GUILD_CREATE / voice state dispatches (spec §3.5, §4.2).

use std::collections::HashMap;

use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::Event;

/// Snapshot of what the UI needs.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub user: Option<User>,
    /// In the user's server-list order (the official app's: `user_settings.guild_folders`).
    pub guilds: Vec<Guild>,
    /// Our own voice connection (pending until `connection_id` is known).
    pub voice: Option<OwnVoice>,
}

#[derive(Clone, Debug)]
pub struct User {
    pub id: String,
    pub username: String,
    pub display_name: String,
}

#[derive(Clone, Debug)]
pub struct Guild {
    pub id: String,
    pub name: String,
    /// Not loaded yet; full data arrives with a later GUILD_CREATE.
    pub unavailable: bool,
    /// Has the `VOICE_E2EE` feature (drives the runtime E2EE toggle, voice spec §2).
    pub voice_e2ee: bool,
    /// Sorted by position.
    pub voice_channels: Vec<VoiceChannel>,
}

#[derive(Clone, Debug)]
pub struct VoiceChannel {
    pub id: String,
    pub name: String,
    pub position: i64,
    /// P2P-pinned channel: can't be used by this client once a call is running there.
    pub rtc_p2p: bool,
    pub members: Vec<VoiceMember>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceMember {
    pub user_id: String,
    pub display_name: String,
    pub connection_id: String,
    pub self_mute: bool,
    pub self_deaf: bool,
    pub self_stream: bool,
    pub viewer_stream_keys: Vec<String>,
    pub e2ee_capable: bool,
    /// `guild:channel:connection` when `self_stream`; also the stream key to pass to `set_viewing`.
    pub stream_key: Option<String>,
}

impl VoiceMember {
    /// LiveKit participant identity: `user_{user_id}_{connection_id}`.
    pub fn identity(&self) -> String {
        format!("user_{}_{}", self.user_id, self.connection_id)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OwnVoice {
    pub guild_id: String,
    pub channel_id: String,
    pub connection_id: Option<String>,
    pub self_stream: bool,
    pub viewing: Vec<String>,
}

// ---- raw wire types (only the fields we use; unknown fields ignored) ----

fn nd<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct RawReady {
    session_id: String,
    user: RawUser,
    #[serde(default, deserialize_with = "nd")]
    guilds: Vec<RawGuild>,
    #[serde(default, deserialize_with = "nd")]
    users: Vec<RawUser>,
    user_settings: Option<RawSettings>,
}

/// READY `user_settings` / USER_SETTINGS_UPDATE: only the server-list order.
#[derive(Deserialize)]
struct RawSettings {
    /// `{id, name, color, flags, icon, guild_ids}`; id -1 = guilds outside folders. Kept as JSON
    /// so a reorder can send folders back unchanged.
    guild_folders: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct RawUser {
    id: String,
    username: Option<String>,
    global_name: Option<String>,
}

#[derive(Deserialize)]
struct RawGuild {
    id: String,
    #[serde(default, deserialize_with = "nd")]
    unavailable: bool,
    properties: Option<RawGuildProps>,
    #[serde(default, deserialize_with = "nd")]
    channels: Vec<RawChannel>,
    #[serde(default, deserialize_with = "nd")]
    members: Vec<RawMember>,
    #[serde(default, deserialize_with = "nd")]
    voice_states: Vec<RawVoiceState>,
}

#[derive(Deserialize)]
struct RawGuildProps {
    name: Option<String>,
    features: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RawChannel {
    id: String,
    #[serde(rename = "type")]
    kind: i64,
    guild_id: Option<String>,
    name: Option<String>,
    #[serde(default, deserialize_with = "nd")]
    position: i64,
    #[serde(default, deserialize_with = "nd")]
    rtc_p2p: bool,
}

#[derive(Deserialize)]
struct RawMember {
    user: Option<RawUser>,
    nick: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct RawVoiceState {
    guild_id: Option<String>,
    channel_id: Option<String>,
    user_id: Option<String>,
    connection_id: Option<String>,
    session_id: Option<String>,
    member: Option<RawMember>,
    #[serde(default, deserialize_with = "nd")]
    self_mute: bool,
    #[serde(default, deserialize_with = "nd")]
    self_deaf: bool,
    #[serde(default, deserialize_with = "nd")]
    self_stream: bool,
    #[serde(default, deserialize_with = "nd")]
    viewer_stream_keys: Vec<String>,
    #[serde(default, deserialize_with = "nd")]
    e2ee_capable: bool,
}

#[derive(Deserialize)]
struct RawGuildDelete {
    id: String,
    #[serde(default, deserialize_with = "nd")]
    unavailable: bool,
}

#[derive(Deserialize)]
struct RawGuildUpdate {
    id: String,
    name: Option<String>,
    features: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RawPassive {
    guild_id: String,
    #[serde(default, deserialize_with = "nd")]
    voice_states: Vec<RawVoiceState>,
}

const GUILD_VOICE: i64 = 2;

fn has_voice_e2ee(features: &[String]) -> bool {
    features.iter().any(|f| f == "VOICE_E2EE")
}

#[derive(Default)]
pub(crate) struct Model {
    pub snap: Snapshot,
    pub session_id: Option<String>,
    /// user id -> global name / username
    names: HashMap<String, String>,
    /// (guild id, user id) -> nickname
    nicks: HashMap<(String, String), String>,
    guild_folders: Vec<Value>,
}

/// Folder id of guilds that are not in a folder.
const UNCATEGORIZED: i64 = -1;

fn folder_guild_ids(f: &Value) -> impl Iterator<Item = &str> {
    f.get("guild_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

impl Model {
    /// Applies a dispatch (except VOICE_SERVER_UPDATE, handled by the connection) and returns UI
    /// events. `d` is the raw JSON payload: it is deserialized straight into the typed structs
    /// (unused fields are skipped without allocating), and not at all for other events.
    pub fn apply(&mut self, t: &str, d: &str) -> Vec<Event> {
        let r = match t {
            "READY" => serde_json::from_str(d).map(|r| self.ready(r)),
            "GUILD_CREATE" | "GUILD_SYNC" => serde_json::from_str(d).map(|g| {
                self.upsert_guild(g);
                vec![Event::GuildsChanged]
            }),
            "GUILD_UPDATE" => serde_json::from_str(d).map(|u: RawGuildUpdate| {
                let Some(g) = self.guild_mut(&u.id) else { return vec![] };
                if let Some(f) = u.features {
                    g.voice_e2ee = has_voice_e2ee(&f);
                }
                match u.name {
                    Some(name) => {
                        g.name = name;
                        vec![Event::GuildsChanged]
                    }
                    None => vec![],
                }
            }),
            "GUILD_DELETE" => serde_json::from_str(d).map(|g: RawGuildDelete| {
                if g.unavailable {
                    if let Some(x) = self.guild_mut(&g.id) {
                        x.unavailable = true;
                        x.voice_channels.clear();
                    }
                } else {
                    self.snap.guilds.retain(|x| x.id != g.id);
                }
                vec![Event::GuildsChanged]
            }),
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                serde_json::from_str(d).map(|c: RawChannel| self.upsert_channel(c))
            }
            "CHANNEL_DELETE" => serde_json::from_str(d).map(|c: RawChannel| {
                let gid = c.guild_id.unwrap_or_default();
                match self.guild_mut(&gid) {
                    Some(g) => {
                        g.voice_channels.retain(|x| x.id != c.id);
                        vec![Event::GuildsChanged]
                    }
                    None => vec![],
                }
            }),
            "USER_SETTINGS_UPDATE" => serde_json::from_str(d).map(|u: RawSettings| match u.guild_folders {
                Some(f) => {
                    self.guild_folders = f;
                    self.sort_guilds();
                    vec![Event::GuildsChanged]
                }
                None => vec![],
            }),
            "VOICE_STATE_UPDATE" => serde_json::from_str(d).map(|vs| self.voice_state(None, vs)),
            "PASSIVE_UPDATES" => serde_json::from_str(d).map(|p: RawPassive| {
                let gid = p.guild_id;
                let mut events: Vec<Event> = vec![];
                for e in p.voice_states.into_iter().flat_map(|vs| self.voice_state(Some(&gid), vs)) {
                    // One event per affected channel for the whole batch.
                    if !events.contains(&e) {
                        events.push(e);
                    }
                }
                events
            }),
            _ => Ok(vec![]),
        };
        r.unwrap_or_else(|e| {
            tracing::warn!("failed to parse {t}: {e}");
            vec![]
        })
    }

    fn ready(&mut self, r: RawReady) -> Vec<Event> {
        self.session_id = Some(r.session_id);
        self.snap.guilds.clear();
        self.nicks.clear();
        for u in r.users.iter().chain(std::iter::once(&r.user)) {
            self.learn_user(u);
        }
        self.snap.user = Some(User {
            id: r.user.id.clone(),
            username: r.user.username.clone().unwrap_or_default(),
            display_name: self.names.get(&r.user.id).cloned().unwrap_or_default(),
        });
        self.guild_folders = r.user_settings.and_then(|s| s.guild_folders).unwrap_or_default();
        for g in r.guilds {
            self.upsert_guild(g);
        }
        self.sort_guilds();
        vec![Event::Ready]
    }

    /// Guild ids in folder order (each once), with their folder index (`None` = not in a folder).
    /// Guilds missing from the folders come first, like in the official app.
    fn guild_order(&self) -> Vec<(String, Option<usize>)> {
        let mut seen = std::collections::HashSet::new();
        let mut placed = vec![];
        for (fi, f) in self.guild_folders.iter().enumerate() {
            let folder = (f.get("id").and_then(Value::as_i64) != Some(UNCATEGORIZED)).then_some(fi);
            for id in folder_guild_ids(f) {
                if seen.insert(id) {
                    placed.push((id.to_owned(), folder));
                }
            }
        }
        // `snap.guilds` is sorted: the unplaced ones are already first, in display order.
        let unplaced = self.snap.guilds.iter().filter(|g| !seen.contains(g.id.as_str())).map(|g| (g.id.clone(), None));
        unplaced.collect::<Vec<_>>().into_iter().chain(placed).collect()
    }

    /// Sorts `snap.guilds` like the official app's server list.
    fn sort_guilds(&mut self) {
        let mut pos = HashMap::new();
        for id in self.guild_folders.iter().flat_map(folder_guild_ids) {
            let n = pos.len();
            pos.entry(id).or_insert(n);
        }
        self.snap.guilds.sort_by(|a, b| match (pos.get(a.id.as_str()), pos.get(b.id.as_str())) {
            // The official app lists these newest-first by reversed name order.
            (None, None) => b.name.cmp(&a.name),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => x.cmp(y),
        });
    }

    /// Moves guild `id` before guild `before` (`None`: to the end) and returns the new
    /// `guild_folders` to save, or `None` if nothing changed. A guild stays in its folder while
    /// next to it, joins a folder when dropped between two of its guilds, else leaves folders.
    pub fn move_guild(&mut self, id: &str, before: Option<&str>) -> Option<Value> {
        let mut items = self.guild_order();
        let from = items.iter().position(|(g, _)| g == id)?;
        let (g, own) = items.remove(from);
        let to = match before {
            Some(b) => items.iter().position(|(x, _)| x == b)?,
            None => items.len(),
        };
        let prev = to.checked_sub(1).map(|i| items[i].1);
        let next = items.get(to).map(|x| x.1);
        let folder = if own.is_some() && (prev == Some(own) || next == Some(own)) {
            own
        } else {
            match (prev, next) {
                (Some(Some(a)), Some(Some(b))) if a == b => Some(a),
                _ => None,
            }
        };
        if to == from && folder == own {
            return None;
        }
        items.insert(to, (g, folder));

        let mut folders: Vec<Value> = vec![];
        let mut run: Option<(Option<usize>, Vec<Value>)> = None;
        for item in items.into_iter().map(Some).chain([None]) {
            let key = item.as_ref().map(|(_, f)| *f);
            if let Some((rf, ids)) = run.take_if(|(rf, _)| Some(*rf) != key) {
                let mut folder = match rf {
                    Some(fi) => self.guild_folders[fi].clone(),
                    None => json!({"id": UNCATEGORIZED}),
                };
                folder["guild_ids"] = Value::Array(ids);
                folders.push(folder);
            }
            if let Some((gid, f)) = item {
                run.get_or_insert_with(|| (f, vec![])).1.push(Value::String(gid));
            }
        }
        self.guild_folders = folders;
        self.sort_guilds();
        Some(Value::Array(self.guild_folders.clone()))
    }

    fn learn_user(&mut self, u: &RawUser) {
        if let Some(n) = u.global_name.as_ref().or(u.username.as_ref()) {
            self.names.insert(u.id.clone(), n.clone());
        }
    }

    fn learn_member(&mut self, gid: &str, m: &RawMember) {
        let Some(u) = &m.user else { return };
        self.learn_user(u);
        let key = (gid.to_owned(), u.id.clone());
        match &m.nick {
            Some(n) => self.nicks.insert(key, n.clone()),
            None => self.nicks.remove(&key),
        };
    }

    fn display_name(&self, gid: &str, uid: &str) -> String {
        self.nicks
            .get(&(gid.to_owned(), uid.to_owned()))
            .or_else(|| self.names.get(uid))
            .cloned()
            .unwrap_or_else(|| uid.to_owned())
    }

    fn guild_mut(&mut self, id: &str) -> Option<&mut Guild> {
        self.snap.guilds.iter_mut().find(|g| g.id == id)
    }

    fn upsert_guild(&mut self, g: RawGuild) {
        for m in &g.members {
            self.learn_member(&g.id, m);
        }
        let mut channels: Vec<VoiceChannel> = g
            .channels
            .into_iter()
            .filter(|c| c.kind == GUILD_VOICE)
            .map(|c| VoiceChannel {
                id: c.id,
                name: c.name.unwrap_or_default(),
                position: c.position,
                rtc_p2p: c.rtc_p2p,
                members: vec![],
            })
            .collect();
        sort_channels(&mut channels);
        let (name, features) = g.properties.map(|p| (p.name, p.features)).unwrap_or_default();
        let guild = Guild {
            name: name.unwrap_or_default(),
            id: g.id.clone(),
            unavailable: g.unavailable,
            voice_e2ee: features.as_deref().is_some_and(has_voice_e2ee),
            voice_channels: channels,
        };
        match self.guild_mut(&g.id) {
            Some(existing) => {
                // An unavailable stub must not wipe a known name.
                let name = if guild.name.is_empty() { std::mem::take(&mut existing.name) } else { guild.name.clone() };
                let voice_e2ee = if features.is_none() { existing.voice_e2ee } else { guild.voice_e2ee };
                *existing = Guild { name, voice_e2ee, ..guild };
            }
            None => {
                self.snap.guilds.push(guild);
                self.sort_guilds();
            }
        }
        for vs in g.voice_states {
            self.voice_state(Some(&g.id), vs);
        }
    }

    fn upsert_channel(&mut self, c: RawChannel) -> Vec<Event> {
        let Some(g) = self.guild_mut(c.guild_id.as_deref().unwrap_or_default()) else { return vec![] };
        let existing = g.voice_channels.iter().position(|x| x.id == c.id);
        match (existing, c.kind == GUILD_VOICE) {
            (Some(i), true) => {
                let ch = &mut g.voice_channels[i];
                ch.name = c.name.unwrap_or_default();
                ch.position = c.position;
                ch.rtc_p2p = c.rtc_p2p;
            }
            (None, true) => g.voice_channels.push(VoiceChannel {
                id: c.id,
                name: c.name.unwrap_or_default(),
                position: c.position,
                rtc_p2p: c.rtc_p2p,
                members: vec![],
            }),
            (Some(i), false) => {
                g.voice_channels.remove(i);
            }
            (None, false) => return vec![],
        }
        sort_channels(&mut g.voice_channels);
        vec![Event::GuildsChanged]
    }

    /// Applies one voice state; returns `VoiceStatesChanged` for each affected channel (none
    /// when the member entry is already exactly like this).
    pub fn voice_state(&mut self, gid: Option<&str>, vs: RawVoiceState) -> Vec<Event> {
        let Some(gid) = vs.guild_id.as_deref().or(gid).map(str::to_owned) else { return vec![] };
        let Some(uid) = vs.user_id.clone().or_else(|| vs.member.as_ref()?.user.as_ref().map(|u| u.id.clone()))
        else {
            return vec![];
        };
        if let Some(m) = &vs.member {
            self.learn_member(&gid, m);
        }
        let mut events = self.own_voice_update(&gid, &vs);
        let display_name = self.display_name(&gid, &uid);
        let Some(g) = self.guild_mut(&gid) else { return events };
        let conn = vs.connection_id.clone().unwrap_or_default();
        let is_old = |m: &VoiceMember| if conn.is_empty() { m.user_id == uid } else { m.connection_id == conn };
        let target = vs.channel_id.as_ref().and_then(|cid| g.voice_channels.iter().position(|c| &c.id == cid));
        let member = target.map(|i| VoiceMember {
            stream_key: vs.self_stream.then(|| format!("{gid}:{}:{conn}", g.voice_channels[i].id)),
            user_id: uid.clone(),
            display_name,
            connection_id: conn.clone(),
            self_mute: vs.self_mute,
            self_deaf: vs.self_deaf,
            self_stream: vs.self_stream,
            viewer_stream_keys: vs.viewer_stream_keys,
            e2ee_capable: vs.e2ee_capable,
        });

        // Unchanged (e.g. a periodic PASSIVE_UPDATES batch): the only entry for this connection
        // is already in the target channel with the same data.
        let olds: Vec<(usize, &VoiceMember)> = g
            .voice_channels
            .iter()
            .enumerate()
            .flat_map(|(i, c)| c.members.iter().filter(|m| is_old(m)).map(move |m| (i, m)))
            .collect();
        if let (Some(t), Some(new), [(i, old)]) = (target, &member, &olds[..])
            && *i == t
            && *old == new
        {
            return events;
        }

        let mut changed: Vec<Option<String>> = vec![];
        // Remove the old entry for this connection (or user, if no connection id).
        for ch in &mut g.voice_channels {
            let before = ch.members.len();
            ch.members.retain(|m| !is_old(m));
            if ch.members.len() != before {
                changed.push(Some(ch.id.clone()));
            }
        }
        if let (Some(i), Some(member)) = (target, member) {
            let ch = &mut g.voice_channels[i];
            ch.members.push(member);
            let cid = &ch.id;
            if !changed.contains(&Some(cid.clone())) {
                changed.push(Some(cid.clone()));
            }
        }
        if changed.is_empty() {
            changed.push(vs.channel_id.clone());
        }
        events.extend(changed.into_iter().map(|channel_id| Event::VoiceStatesChanged { guild_id: gid.clone(), channel_id }));
        events
    }

    /// Tracks our own connection from voice state broadcasts.
    fn own_voice_update(&mut self, gid: &str, vs: &RawVoiceState) -> Vec<Event> {
        let Some(own) = self.snap.voice.as_mut() else { return vec![] };
        if own.guild_id != gid {
            return vec![];
        }
        match (&own.connection_id, &vs.connection_id) {
            (Some(mine), Some(theirs)) if mine == theirs => match &vs.channel_id {
                Some(cid) => own.channel_id = cid.clone(),
                None => {
                    self.snap.voice = None;
                    return vec![Event::VoiceError("Disconnected from the voice channel".into())];
                }
            },
            (None, Some(theirs))
                if vs.session_id.is_some()
                    && vs.session_id == self.session_id
                    && vs.channel_id.as_deref() == Some(&own.channel_id) =>
            {
                own.connection_id = Some(theirs.clone());
            }
            _ => {}
        }
        vec![]
    }

    pub fn channel_is_p2p_pinned(&self, gid: &str, cid: &str) -> bool {
        self.snap
            .guilds
            .iter()
            .find(|g| g.id == gid)
            .and_then(|g| g.voice_channels.iter().find(|c| c.id == cid))
            .is_some_and(|c| c.rtc_p2p)
    }
}

fn sort_channels(c: &mut [VoiceChannel]) {
    c.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn apply(m: &mut Model, t: &str, d: Value) -> Vec<Event> {
        m.apply(t, &d.to_string())
    }

    fn ready_json() -> Value {
        json!({
          "session_id": "6f1d0b7c9a2e4f83b5c1d9e7a4f20b13", "version": 1,
          "user": {"id": "1189375284394692700", "username": "me", "discriminator": "0001", "global_name": "Me"},
          "users": [{"id": "42", "username": "bob", "global_name": null}],
          "guilds": [
            {"id": "1189375284394692608",
             "properties": {"id": "1189375284394692608", "name": "My Server", "icon": null, "owner_id": "1189375284394692700"},
             "channels": [
               {"id": "1189375284394692609", "type": 0, "guild_id": "1189375284394692608", "name": "general", "position": 0, "parent_id": null},
               {"id": "1189375284394692611", "type": 2, "guild_id": "1189375284394692608", "name": "Second", "position": 5,
                "bitrate": 64000, "user_limit": 0, "rtc_region": null, "rtc_p2p": null, "permission_overwrites": []},
               {"id": "1189375284394692610", "type": 2, "guild_id": "1189375284394692608", "name": "Voice", "position": 1,
                "bitrate": 64000, "user_limit": 0, "rtc_region": null, "rtc_p2p": false, "permission_overwrites": []}],
             "roles": [], "members": [{"user": {"id": "42"}, "nick": "Bobby", "roles": []}],
             "voice_states": [{"guild_id": "1189375284394692608", "channel_id": "1189375284394692610", "user_id": "42",
                "connection_id": "c1", "session_id": "other", "member": null, "mute": false, "deaf": false,
                "self_mute": false, "self_deaf": false, "self_video": false, "self_stream": true, "is_mobile": false,
                "suppress": false, "viewer_stream_keys": [], "e2ee_capable": true, "p2p": false, "version": 1}],
             "member_count": 3, "online_count": 2,
             "emojis": [], "stickers": [], "presences": [], "joined_at": "2026-01-01T00:00:00.000Z"},
            {"id": "1189375284394699999", "unavailable": true}],
          "rtc_regions": [{"id": "automatic", "name": "Automatic", "emoji": "🌐"}]
        })
    }

    #[test]
    fn guild_order_and_moves() {
        let g = |id: &str| json!({"id": id, "properties": {"name": id}});
        let mut m = Model::default();
        apply(&mut m, "READY", json!({"session_id": "s", "user": {"id": "1"},
            "guilds": [g("e"), g("d"), g("c"), g("b"), g("a"), g("z")],
            "user_settings": {"guild_folders": [
                {"id": -1, "guild_ids": ["a", "b"]},
                {"id": 1, "name": "F", "color": 5, "guild_ids": ["c", "d", "gone"]},
                {"id": -1, "guild_ids": ["e"]}]}}));
        let order = |m: &Model| m.snap.guilds.iter().map(|g| g.id.as_str()).collect::<Vec<_>>().join("");
        // "z" is in no folder: first.
        assert_eq!(order(&m), "zabcde");
        // Between a guild outside folders and a folder: outside folders.
        let f = m.move_guild("e", Some("c")).unwrap();
        assert_eq!(order(&m), "zabecd");
        assert_eq!(f, json!([{"id": -1, "guild_ids": ["z", "a", "b", "e"]},
            {"id": 1, "name": "F", "color": 5, "guild_ids": ["c", "d", "gone"]}]));
        // Between two guilds of a folder: joins it.
        let f = m.move_guild("a", Some("d")).unwrap();
        assert_eq!(order(&m), "zbecad");
        assert_eq!(f[1]["guild_ids"], json!(["c", "a", "d", "gone"]));
        // Next to its own folder: stays in it.
        m.move_guild("c", None).unwrap();
        assert_eq!(order(&m), "zbeadc");
        assert_eq!(m.guild_folders[1]["guild_ids"], json!(["a", "d", "gone", "c"]));
        assert_eq!(m.move_guild("z", Some("b")), None);
        // The server's echo replaces the order.
        apply(&mut m, "USER_SETTINGS_UPDATE", json!({"guild_folders": [{"id": -1, "guild_ids": ["e", "d", "c", "b", "a", "z"]}]}));
        assert_eq!(order(&m), "edcbaz");
    }

    #[test]
    fn parses_ready() {
        let mut m = Model::default();
        assert!(matches!(apply(&mut m, "READY", ready_json())[..], [Event::Ready]));
        assert_eq!(m.session_id.as_deref(), Some("6f1d0b7c9a2e4f83b5c1d9e7a4f20b13"));
        let s = &m.snap;
        assert_eq!(s.user.as_ref().unwrap().display_name, "Me");
        assert_eq!(s.guilds.len(), 2);
        let g = &s.guilds[0];
        assert_eq!(g.name, "My Server");
        let names: Vec<_> = g.voice_channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Voice", "Second"]);
        let bob = &g.voice_channels[0].members[0];
        assert_eq!(bob.display_name, "Bobby");
        assert_eq!(bob.stream_key.as_deref(), Some("1189375284394692608:1189375284394692610:c1"));
        assert_eq!(bob.identity(), "user_42_c1");
        assert!(s.guilds[1].unavailable);
    }

    #[test]
    fn lazy_guild_create_fills_unavailable() {
        let mut m = Model::default();
        apply(&mut m, "READY", ready_json());
        let ev = apply(
            &mut m,
            "GUILD_CREATE",
            json!({"id": "1189375284394699999", "properties": {"name": "Late"},
                   "channels": [{"id": "9", "type": 2, "guild_id": "1189375284394699999", "name": "VC", "position": 0}],
                   "members": [], "voice_states": [], "roles": []}),
        );
        assert!(matches!(ev[..], [Event::GuildsChanged]));
        let g = &m.snap.guilds[1];
        assert!(!g.unavailable);
        assert_eq!(g.name, "Late");
        assert_eq!(g.voice_channels[0].name, "VC");
    }

    #[test]
    fn voice_state_move_and_leave() {
        let mut m = Model::default();
        apply(&mut m, "READY", ready_json());
        let vs = |cid: Value| {
            json!({"guild_id": "1189375284394692608", "channel_id": cid, "user_id": "42", "connection_id": "c1",
                   "session_id": "other", "member": {"user": {"id": "42", "username": "bob"}, "nick": null, "roles": []},
                   "self_mute": true, "self_deaf": false, "self_stream": false, "viewer_stream_keys": ["a:b:c"]})
        };
        let ev = apply(&mut m, "VOICE_STATE_UPDATE", vs(json!("1189375284394692611")));
        assert_eq!(ev.len(), 2);
        let g = &m.snap.guilds[0];
        assert!(g.voice_channels[0].members.is_empty());
        let bob = &g.voice_channels[1].members[0];
        assert_eq!(bob.display_name, "bob");
        assert_eq!(bob.stream_key, None);
        assert_eq!(bob.viewer_stream_keys, ["a:b:c"]);

        apply(&mut m, "VOICE_STATE_UPDATE", vs(Value::Null));
        assert!(m.snap.guilds[0].voice_channels.iter().all(|c| c.members.is_empty()));
    }

    #[test]
    fn own_voice_tracking() {
        let mut m = Model::default();
        apply(&mut m, "READY", ready_json());
        m.snap.voice = Some(OwnVoice {
            guild_id: "1189375284394692608".into(),
            channel_id: "1189375284394692610".into(),
            connection_id: None,
            self_stream: false,
            viewing: vec![],
        });
        let mine = |cid: Value| {
            json!({"guild_id": "1189375284394692608", "channel_id": cid, "user_id": "1189375284394692700",
                   "connection_id": "mine", "session_id": "6f1d0b7c9a2e4f83b5c1d9e7a4f20b13"})
        };
        apply(&mut m, "VOICE_STATE_UPDATE", mine(json!("1189375284394692610")));
        assert_eq!(m.snap.voice.as_ref().unwrap().connection_id.as_deref(), Some("mine"));
        let ev = apply(&mut m, "VOICE_STATE_UPDATE", mine(Value::Null));
        assert!(m.snap.voice.is_none());
        assert!(matches!(ev[0], Event::VoiceError(_)));
    }

    #[test]
    fn passive_updates_and_channel_events() {
        let mut m = Model::default();
        apply(&mut m, "READY", ready_json());
        apply(
            &mut m,
            "PASSIVE_UPDATES",
            json!({"guild_id": "1189375284394692608", "channels": {},
                   "voice_states": [{"channel_id": null, "user_id": "42", "connection_id": "c1"}]}),
        );
        assert!(m.snap.guilds[0].voice_channels[0].members.is_empty());
        apply(&mut m, "CHANNEL_UPDATE", json!({"id": "1189375284394692611", "type": 2, "guild_id": "1189375284394692608", "name": "Top", "position": -1}));
        assert_eq!(m.snap.guilds[0].voice_channels[0].name, "Top");
        apply(&mut m, "CHANNEL_DELETE", json!({"id": "1189375284394692611", "type": 2, "guild_id": "1189375284394692608"}));
        assert_eq!(m.snap.guilds[0].voice_channels.len(), 1);
    }
}

/// Per-thread allocation tracking for the parsing tests (test binary only).
#[cfg(test)]
mod alloc_track {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static CUR: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    struct Track;

    #[global_allocator]
    static TRACK: Track = Track;

    fn add(delta: isize) {
        let _ = CUR.try_with(|c| {
            let v = c.get() + delta;
            c.set(v);
            PEAK.with(|p| p.set(p.get().max(v)));
        });
    }

    unsafe impl GlobalAlloc for Track {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            add(l.size() as isize);
            unsafe { System.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            add(-(l.size() as isize));
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            add(new as isize - l.size() as isize);
            unsafe { System.realloc(p, l, new) }
        }
    }

    /// Runs `f` and returns its result and the peak bytes allocated on this thread meanwhile.
    pub fn peak<R>(f: impl FnOnce() -> R) -> (R, usize) {
        let base = CUR.with(Cell::get);
        PEAK.with(|p| p.set(base));
        let r = f();
        (r, (PEAK.with(Cell::get) - base) as usize)
    }
}

#[cfg(test)]
mod big_tests {
    use super::alloc_track::peak;
    use super::*;
    use serde_json::{Value, json};

    const GUILDS: usize = 60;
    const CHANNELS: usize = 40; // every 4th is a voice channel
    const MEMBERS: usize = 300;
    const VOICE: usize = 25;

    /// A READY frame shaped like the server's, with lots of fields we don't use.
    fn big_ready_frame() -> String {
        let guilds: Vec<Value> = (0..GUILDS)
            .map(|g| {
                let gid = format!("1189375284394{g:06}");
                let channels: Vec<Value> = (0..CHANNELS)
                    .map(|c| json!({"id": format!("{gid}{c:03}"), "type": if c % 4 == 0 { 2 } else { 0 },
                        "guild_id": gid, "name": format!("channel-{c}"), "position": c, "parent_id": null,
                        "topic": "x".repeat(80), "bitrate": 64000, "user_limit": 0, "rtc_region": null, "rtc_p2p": false,
                        "permission_overwrites": [{"id": gid, "type": 0, "allow": "0", "deny": "1024"}]}))
                    .collect();
                let members: Vec<Value> = (0..MEMBERS)
                    .map(|m| json!({"user": {"id": format!("77{g:04}{m:05}"), "username": format!("user{m}"),
                        "global_name": format!("User {m}"), "avatar": "0123456789abcdef0123456789abcdef", "flags": 0},
                        "nick": if m % 3 == 0 { Value::from(format!("nick{m}")) } else { Value::Null },
                        "roles": [format!("{gid}1"), format!("{gid}2")], "joined_at": "2026-01-01T00:00:00.000Z",
                        "mute": false, "deaf": false}))
                    .collect();
                let voice_states: Vec<Value> = (0..VOICE)
                    .map(|v| json!({"guild_id": gid, "channel_id": format!("{gid}{:03}", (v % (CHANNELS / 4)) * 4),
                        "user_id": format!("77{g:04}{v:05}"), "connection_id": format!("conn{v}"), "session_id": "other",
                        "member": null, "mute": false, "deaf": false, "self_mute": v % 2 == 0, "self_deaf": false,
                        "self_video": false, "self_stream": v % 5 == 0, "is_mobile": false, "suppress": false,
                        "viewer_stream_keys": [], "e2ee_capable": true, "p2p": false, "version": 1}))
                    .collect();
                json!({"id": gid,
                    "properties": {"id": gid, "name": format!("Guild {g}"), "icon": null, "owner_id": "1",
                                   "features": ["VOICE_E2EE", "ANIMATED_ICON"], "description": "d".repeat(200)},
                    "channels": channels, "members": members, "voice_states": voice_states,
                    "roles": (0..30).map(|r| json!({"id": format!("{gid}{r}"), "name": format!("role{r}"),
                        "permissions": "1071698660929", "color": 0, "position": r})).collect::<Vec<_>>(),
                    "emojis": (0..50).map(|e| json!({"id": format!("{gid}{e}"), "name": format!("emoji{e}"),
                        "animated": false})).collect::<Vec<_>>(),
                    "stickers": [], "presences": [], "member_count": MEMBERS, "online_count": 10,
                    "joined_at": "2026-01-01T00:00:00.000Z"})
            })
            .collect();
        let d = json!({"session_id": "s", "version": 1,
            "user": {"id": "1", "username": "me", "global_name": "Me"},
            "users": (0..500).map(|u| json!({"id": format!("88{u:06}"), "username": format!("f{u}"),
                "global_name": null, "avatar": null})).collect::<Vec<_>>(),
            "private_channels": (0..300).map(|c| json!({"id": format!("99{c:06}"), "type": 1,
                "recipient_ids": [format!("88{c:06}")], "last_message_id": "123456789012345678"})).collect::<Vec<_>>(),
            "read_states": (0..2000).map(|r| json!({"id": format!("55{r:06}"), "last_message_id": "123456789012345678",
                "mention_count": 0})).collect::<Vec<_>>(),
            "guilds": guilds});
        json!({"op": 0, "s": 1, "t": "READY", "d": d}).to_string()
    }

    /// Parsing READY straight into the typed structs needs a small fraction of the memory the
    /// old Value tree + clone + from_value path needed, and gives the same result.
    #[test]
    fn big_ready_peak_allocation() {
        let text = big_ready_frame();

        let (old, old_peak) = peak(|| {
            let p: Value = serde_json::from_str(&text).unwrap();
            let d = p.get("d").cloned().unwrap();
            serde_json::from_value::<RawReady>(d).unwrap()
        });
        let (new, new_peak) = peak(|| {
            let p: crate::gateway::Envelope = serde_json::from_str(&text).unwrap();
            serde_json::from_str::<RawReady>(p.d.unwrap().get()).unwrap()
        });
        eprintln!(
            "READY {:.1} MB: Value path peak {:.1} MB, typed path peak {:.1} MB",
            text.len() as f64 / 1e6,
            old_peak as f64 / 1e6,
            new_peak as f64 / 1e6
        );
        assert_eq!(old.guilds.len(), new.guilds.len());
        assert!(new_peak * 4 < old_peak, "typed {new_peak} B vs Value {old_peak} B");

        let mut m = Model::default();
        let (events, apply_peak) = peak(|| {
            let p: crate::gateway::Envelope = serde_json::from_str(&text).unwrap();
            m.apply("READY", p.d.unwrap().get())
        });
        eprintln!("Model::apply(READY) peak {:.1} MB", apply_peak as f64 / 1e6);
        assert!(matches!(events[..], [Event::Ready]));
        assert_eq!(m.snap.guilds.len(), GUILDS);
        let g = &m.snap.guilds[GUILDS - 1];
        assert!(g.voice_e2ee);
        assert_eq!(g.voice_channels.len(), CHANNELS / 4);
        let in_voice: usize = g.voice_channels.iter().map(|c| c.members.len()).sum();
        assert_eq!(in_voice, VOICE);
        assert!(new_peak < text.len(), "typed parse should need less than the frame text");
    }

    /// A passive batch that repeats the known voice states changes nothing and emits nothing;
    /// a real change emits one event per affected channel.
    #[test]
    fn passive_batch_unchanged_is_silent() {
        let text = big_ready_frame();
        let p: crate::gateway::Envelope = serde_json::from_str(&text).unwrap();
        let ready: Value = serde_json::from_str(p.d.unwrap().get()).unwrap();
        let mut m = Model::default();
        m.apply("READY", p.d.unwrap().get());
        let g = &ready["guilds"][0];
        let mut batch = json!({"guild_id": g["id"], "voice_states": g["voice_states"]});
        assert!(m.apply("PASSIVE_UPDATES", &batch.to_string()).is_empty());

        // Two members of the same channel (0 and 10) and one elsewhere deafen: one event per channel.
        for i in [0, 1, CHANNELS / 4] {
            batch["voice_states"][i]["self_deaf"] = json!(true);
        }
        let ev = m.apply("PASSIVE_UPDATES", &batch.to_string());
        let ch = |i: usize| Some(g["voice_states"][i]["channel_id"].as_str().unwrap().to_owned());
        let gid = g["id"].as_str().unwrap().to_owned();
        assert_eq!(
            ev,
            [
                Event::VoiceStatesChanged { guild_id: gid.clone(), channel_id: ch(0) },
                Event::VoiceStatesChanged { guild_id: gid, channel_id: ch(1) },
            ]
        );
    }
}
