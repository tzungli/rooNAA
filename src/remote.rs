//! The buttons on the web page: previous, play, pause, next. What they can do depends on what plays.
//! rooPlayer has the list of songs and says what is possible, the same holds for Spotify. A DLNA app
//! hands over one song and perhaps the one after it.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{locked, App, Origin};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Previous,
    Play,
    Pause,
    Next,
}

impl Action {
    pub fn parse(name: &str) -> Option<Self> {
        serde_json::from_value(json!(name)).ok()
    }
}

fn name(o: Origin) -> &'static str {
    match o {
        Origin::Bridge => "bridge",
        Origin::Dlna => "dlna",
        Origin::Spotify => "spotify",
        Origin::Local => "local",
        Origin::Uac2 => "uac2",
        Origin::Loopback => "loopback",
    }
}

impl App {
    /// `None` if the source cannot tell, because it is an older rooPlayer.
    fn actions_of(&self, from: Origin) -> Option<Vec<Action>> {
        match from {
            Origin::Bridge => self.sender_actions(),
            Origin::Dlna => Some(self.dlna_actions()),
            Origin::Spotify => Some(self.spotify_actions()),
            Origin::Local => Some(self.local_actions()),
            Origin::Uac2 | Origin::Loopback => Some(Vec::new()),
        }
    }

    /// The source that the buttons belong to: what plays, or what can go on.
    fn controlled(&self) -> Option<Origin> {
        let playing = locked(&self.stream).as_ref().map(|a| a.from);
        playing.or_else(|| self.now.shown().map(|s| s.origin)).or_else(|| {
            [Origin::Bridge, Origin::Local, Origin::Spotify, Origin::Dlna].into_iter().find(|o| self.actions_of(*o).is_some_and(|a| !a.is_empty()))
        })
    }

    pub fn controls(&self) -> Value {
        self.controlled().map_or(Value::Null, |o| json!({ "from": name(o), "actions": self.actions_of(o) }))
    }

    pub fn control(self: &Arc<Self>, action: Action) -> Result<Value, String> {
        let from = self.controlled().ok_or("not_possible")?;
        if !self.actions_of(from).is_some_and(|a| a.contains(&action)) {
            return Err("not_possible".into());
        }
        match from {
            Origin::Bridge => self.ask_sender(action),
            Origin::Spotify => self.spotify_control(action),
            Origin::Local => self.local_control(action)?,
            Origin::Uac2 | Origin::Loopback => return Err("not_possible".into()),
            Origin::Dlna => match action {
                // The app keeps the list to itself, so this is the beginning of the song
                Action::Previous => self.dlna_seek(0.0),
                Action::Play => self.dlna_play(),
                Action::Pause => self.dlna_pause(),
                Action::Next => self.dlna_next(),
            }
            .map_err(|e| e.1)?,
        }
        Ok(json!({ "ok": true }))
    }
}
