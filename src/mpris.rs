use crossbeam_channel as channel;
use doobs_mpris::types::{Metadata, MprisDuration, PlaybackStatus};
use doobs_mpris::{Enumerator, MediaPlayer, Player};

#[cfg(feature = "pulsectl")]
use pulsectl::controllers::{DeviceControl, SinkController};

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crate::ctrl_surf::{self, CtrlSurfEvent};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const LOW_VOLUME: f64 = 0.1f64;
const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("DBus error")]
    Dbus(#[from] zbus::Error),

    #[error("DBus method error")]
    Method(#[from] zbus::fdo::Error),

    #[error("MPRIS error")]
    Mpris(#[from] doobs_mpris::Error),

    #[error("MPRIS sending: {}", 0)]
    EventSend(#[from] channel::SendError<Event>),

    #[error("No Players")]
    NoPlayers,

    #[error("Unknown MPRIS player {}", .0)]
    Unknown(Arc<str>),

    #[cfg(feature = "pulsectl")]
    #[error("Volume controller error")]
    Volume(#[from] pulsectl::ControllerError),
}

pub enum Event {
    PlayerSpawned(Arc<str>),
    PlayersChanged,
    Caps(Caps),
    Mixer(ctrl_surf::event::Mixer),
    Data(ctrl_surf::event::Data),
    Transport(ctrl_surf::event::Transport),
}

impl From<ctrl_surf::event::Mixer> for Event {
    fn from(evt: ctrl_surf::event::Mixer) -> Self {
        Self::Mixer(evt)
    }
}

impl From<ctrl_surf::event::Data> for Event {
    fn from(evt: ctrl_surf::event::Data) -> Self {
        Self::Data(evt)
    }
}

impl From<ctrl_surf::data::Track> for Event {
    fn from(evt: ctrl_surf::data::Track) -> Self {
        Self::Data(ctrl_surf::event::Data::Track(evt))
    }
}

impl From<ctrl_surf::event::Transport> for Event {
    fn from(evt: ctrl_surf::event::Transport) -> Self {
        Self::Transport(evt)
    }
}

impl From<PlaybackStatus> for Event {
    fn from(status: PlaybackStatus) -> Self {
        use ctrl_surf::event::Transport;

        match status {
            PlaybackStatus::Playing => Transport::Play.into(),
            PlaybackStatus::Paused => Transport::Pause.into(),
            PlaybackStatus::Stopped => Transport::Stop.into(),
        }
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Caps: u16 {
        const SEEK     = 0b00000001;
        const PREVIOUS = 0b00000010;
        const NEXT     = 0b00000100;
        const VOLUME   = 0b00001000;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub enum Volume {
    Unmuted,
    Muted {
        prev_vol: f64,
    },
    #[default]
    Unknown,
}

impl Volume {
    pub fn is_muted(self) -> bool {
        matches!(self, Self::Muted { .. })
    }
}

#[derive(Debug)]
struct PlayerEntry {
    identity: Arc<str>,
    bus_name: zbus::names::OwnedBusName,
}

struct CurrentPlayer {
    name: Arc<str>,
    player: Player,
    must_stop: Arc<AtomicBool>,
    volume: Volume,
    caps: Caps,
}

pub struct Players {
    connection: zbus::Connection,
    list: Vec<PlayerEntry>,
    cur: Option<CurrentPlayer>,
    evt_tx: channel::Sender<Event>,
    watcher_stop: Arc<AtomicBool>,
    #[cfg(feature = "pulsectl")]
    volume_controller: SinkController,
    #[cfg(feature = "pulsectl")]
    device_index: u32,
}

impl Players {
    pub fn try_new() -> Result<(Self, channel::Receiver<Event>), Error> {
        let connection = zbus::block_on(zbus::Connection::session())?;

        #[cfg(feature = "pulsectl")]
        let (volume_controller, device_index) = {
            let mut volume_controller = SinkController::create()?;
            let default_device = volume_controller.get_default_device()?;

            (volume_controller, default_device.index)
        };

        let (evt_tx, evt_rx) = channel::unbounded();
        let watcher_stop = Arc::new(AtomicBool::new(false));

        Self::spawn_player_watcher(connection.clone(), evt_tx.clone(), watcher_stop.clone());

        Ok((
            Self {
                connection,
                list: Vec::new(),
                cur: None,
                evt_tx,
                watcher_stop,
                #[cfg(feature = "pulsectl")]
                volume_controller,
                #[cfg(feature = "pulsectl")]
                device_index,
            },
            evt_rx,
        ))
    }

    fn spawn_player_watcher(
        connection: zbus::Connection,
        evt_tx: channel::Sender<Event>,
        stopper: Arc<AtomicBool>,
    ) {
        std::thread::spawn(move || {
            if let Err(err) = Self::player_watcher_loop(connection, evt_tx, stopper) {
                log::error!("MPRIS player watcher: {err}");
            }
        });
    }

    fn player_watcher_loop(
        connection: zbus::Connection,
        evt_tx: channel::Sender<Event>,
        stopper: Arc<AtomicBool>,
    ) -> Result<(), Error> {
        use futures_util::StreamExt;

        let enumerator = zbus::block_on(Enumerator::new(&connection))?;
        let mut stream = zbus::block_on(enumerator.receive_changes())?;

        loop {
            if stopper.load(Ordering::Acquire) {
                break;
            }

            match zbus::block_on(stream.next()) {
                Some(Ok(_event)) => {
                    let _ = evt_tx.send(Event::PlayersChanged);
                }
                Some(Err(err)) => {
                    log::error!("MPRIS player watcher error: {err}");
                    break;
                }
                None => break,
            }
        }

        Ok(())
    }

    pub fn refresh(&mut self) -> Result<(), Error> {
        let enumerator = zbus::block_on(Enumerator::new(&self.connection))?;
        let bus_names = zbus::block_on(enumerator.players())?;

        self.list.clear();

        let mut cur_found = false;
        for bus_name in bus_names {
            let media_player =
                zbus::block_on(MediaPlayer::new(&self.connection, bus_name.clone()))?;
            let identity: Arc<str> = match zbus::block_on(media_player.identity()) {
                Ok(identity) => identity.into(),
                Err(_) => continue,
            };

            if let Some(ref cur) = self.cur {
                cur_found |= cur.name == identity;
            }

            self.list.push(PlayerEntry { identity, bus_name });
        }

        if cur_found {
            return Ok(());
        }

        if let Some(ref cur) = self.cur {
            log::debug!("Player {} no longer available", cur.name);
            cur.must_stop.store(true, Ordering::Release);
            self.cur = None;
        }

        if self.list.is_empty() {
            return Ok(());
        }

        let player_name = self.list[0].identity.clone();
        self.set_cur(player_name)
    }

    pub fn has_cur(&self) -> bool {
        self.cur.is_some()
    }

    pub fn cur(&self) -> Option<Arc<str>> {
        self.cur.as_ref().map(|cur| cur.name.clone())
    }

    pub fn list(&self) -> impl Iterator<Item = Arc<str>> + '_ {
        self.list.iter().map(|entry| entry.identity.clone())
    }

    pub fn set_cur(&mut self, name: Arc<str>) -> Result<(), Error> {
        let entry = self
            .list
            .iter()
            .find(|entry| entry.identity == name)
            .ok_or_else(|| Error::Unknown(name.clone()))?;

        if let Some(ref mut cur) = self.cur {
            if cur.name == name {
                return Ok(());
            }

            cur.must_stop.store(true, Ordering::Release);

            // Unmute in case cur player muted at the system level.
            #[cfg(feature = "pulsectl")]
            {
                log::info!("Unmuting using system mixer");
                self.volume_controller
                    .set_device_mute_by_index(self.device_index, false);
                self.evt_tx.send(ctrl_surf::event::Mixer::Unmute.into())?;
            }
        }

        let player = zbus::block_on(Player::new(&self.connection, entry.bus_name.clone()))?;
        let must_stop = self.spawn_loops(name.clone(), entry.bus_name.clone());

        self.cur = Some(CurrentPlayer {
            name,
            player,
            must_stop,
            volume: Volume::default(),
            caps: Caps::empty(),
        });

        Ok(())
    }

    pub fn handle_event(&mut self, event: impl Into<CtrlSurfEvent>) -> Result<(), Error> {
        let evt_tx = self.evt_tx.clone();
        let Some(ref mut cur) = self.cur else {
            return Ok(());
        };

        let player = cur.player.clone();

        use CtrlSurfEvent::*;
        match event.into() {
            Transport(event) => {
                use ctrl_surf::event::Transport::*;
                match event {
                    Play => zbus::block_on(player.play())?,
                    Pause | Stop => {
                        // Don't Stop as that leads to no more track being selected.
                        zbus::block_on(player.pause())?;
                    }
                    PlayPause => zbus::block_on(player.play_pause())?,
                    Previous => zbus::block_on(player.previous())?,
                    Next => zbus::block_on(player.next())?,
                    StepForward => todo!(),
                    StepBackward => todo!(),
                    SetPosition(pos) => {
                        let cur_pos = zbus::block_on(player.position())?
                            .map(|d| d.as_micros() as i64)
                            .unwrap_or(0);
                        let target = pos.as_micros() as i64 - cur_pos;
                        zbus::block_on(player.seek(MprisDuration::from_micros(target)))?;
                    }
                }
            }
            Mixer(event) => {
                use ctrl_surf::event::Mixer::*;
                match event {
                    Volume(value) => zbus::block_on(player.set_volume(value))?,
                    Mute => self.mute(&player)?,
                    Unmute => self.unmute(&player)?,
                }
            }
            DataRequest => {
                cur.caps = Self::get_caps(&player)?;
                Self::send_all_data_inner(&evt_tx, &player, &cur.caps)?;
            }
        }

        Ok(())
    }

    fn get_caps(player: &Player) -> Result<Caps, Error> {
        let mut caps = Caps::empty();
        if zbus::block_on(player.can_seek())? {
            caps.insert(Caps::SEEK);
        }
        if zbus::block_on(player.can_go_previous())? {
            caps.insert(Caps::PREVIOUS);
        }
        if zbus::block_on(player.can_go_next())? {
            caps.insert(Caps::NEXT);
        }

        // Try to set volume to same value to check if player supports it.
        if let Ok(vol) = zbus::block_on(player.volume())
            && zbus::block_on(player.set_volume(vol)).is_ok()
        {
            caps.insert(Caps::VOLUME);
        }

        Ok(caps)
    }

    fn send_all_data_inner(
        evt_tx: &channel::Sender<Event>,
        player: &Player,
        caps: &Caps,
    ) -> Result<(), Error> {
        evt_tx.send(Event::Caps(*caps))?;

        let status = zbus::block_on(player.playback_status())?;
        evt_tx.send(status.into())?;

        if let Ok(vol) = zbus::block_on(player.volume()) {
            evt_tx.send(ctrl_surf::event::Mixer::Volume(vol).into())?;
        }

        Self::send_track_meta_inner(evt_tx, player)?;

        if let Ok(Some(pos)) = zbus::block_on(player.position()) {
            let dur = Duration::from_micros(pos.as_micros().max(0) as u64);
            evt_tx.send(ctrl_surf::event::Data::Position(dur).into())?;
        }

        Ok(())
    }

    fn send_track_meta_inner(
        evt_tx: &channel::Sender<Event>,
        player: &Player,
    ) -> Result<(), Error> {
        if let Ok(meta) = zbus::block_on(player.metadata()) {
            evt_tx.send(ctrl_surf::Track::from(meta).into())?;
        }

        Ok(())
    }

    fn mute(&mut self, player: &Player) -> Result<(), Error> {
        use Volume::*;
        use ctrl_surf::event::Mixer;

        let Some(ref mut cur) = self.cur else {
            return Ok(());
        };

        match cur.volume {
            Unmuted | Unknown => {
                if let Ok(vol) = zbus::block_on(player.volume()) {
                    if vol < f64::EPSILON {
                        // Already muted, but don't know previous volume so keep it low
                        cur.volume = Muted {
                            prev_vol: LOW_VOLUME,
                        };
                        return Ok(());
                    }

                    cur.volume = Muted { prev_vol: vol };
                    zbus::block_on(player.set_volume(0f64))?;
                    return Ok(());
                }
            }
            Muted { .. } => {
                self.evt_tx.send(Mixer::Mute.into())?;
                return Ok(());
            }
        };

        // Volume couldn't be muted using mpris player.

        #[cfg(feature = "pulsectl")]
        {
            log::debug!("Muting using system mixer");
            self.volume_controller
                .set_device_mute_by_index(self.device_index, true);
            cur.volume = Muted {
                prev_vol: LOW_VOLUME,
            };
            self.evt_tx.send(Mixer::Mute.into())?;
        }

        #[cfg(not(feature = "pulsectl"))]
        log::debug!("Muting using system mixer not available");

        Ok(())
    }

    fn unmute(&mut self, player: &Player) -> Result<(), Error> {
        use Volume::*;
        use ctrl_surf::event::Mixer;

        let Some(ref mut cur) = self.cur else {
            return Ok(());
        };

        let can_volume = cur.caps.contains(Caps::VOLUME);

        match cur.volume {
            Muted { prev_vol } => {
                if can_volume {
                    zbus::block_on(player.set_volume(prev_vol))?;
                    cur.volume = Unmuted;
                    return Ok(());
                }
            }
            Unknown => {
                if let Ok(vol) = zbus::block_on(player.volume()) {
                    if vol < f64::EPSILON {
                        // Don't know previous volume so unmute to a low volume
                        zbus::block_on(player.set_volume(LOW_VOLUME))?;
                    }
                    cur.volume = Unmuted;
                    return Ok(());
                }
            }
            Unmuted => {
                self.evt_tx.send(Mixer::Unmute.into())?;
                return Ok(());
            }
        };

        // Volume couldn't be unmuted using mpris player.

        #[cfg(feature = "pulsectl")]
        {
            log::debug!("Unmuting using system mixer");
            self.volume_controller
                .set_device_mute_by_index(self.device_index, false);
            cur.volume = Unmuted;
            self.evt_tx.send(Mixer::Unmute.into())?;
        }

        #[cfg(not(feature = "pulsectl"))]
        log::debug!("Unmuting using system mixer not available");

        Ok(())
    }

    pub fn send_all_data(&mut self) -> Result<(), Error> {
        let evt_tx = self.evt_tx.clone();
        let Some(ref mut cur) = self.cur else {
            return Ok(());
        };

        cur.caps = Self::get_caps(&cur.player)?;
        let caps = cur.caps;
        let player = cur.player.clone();
        Self::send_all_data_inner(&evt_tx, &player, &caps)
    }

    pub fn send_track_meta(&mut self) -> Result<(), Error> {
        let evt_tx = self.evt_tx.clone();
        let Some(ref cur) = self.cur else {
            return Ok(());
        };

        Self::send_track_meta_inner(&evt_tx, &cur.player)
    }

    pub fn unmute_system(&mut self) {
        #[cfg(feature = "pulsectl")]
        {
            log::debug!("Unmuting using system mixer");
            self.volume_controller
                .set_device_mute_by_index(self.device_index, false);
        }
        #[cfg(not(feature = "pulsectl"))]
        log::debug!("Unmuting using system mixer not available");
    }

    fn spawn_loops(
        &mut self,
        name: Arc<str>,
        bus_name: zbus::names::OwnedBusName,
    ) -> Arc<AtomicBool> {
        let must_stop = Arc::new(AtomicBool::new(false));

        let evt_tx = self.evt_tx.clone();
        let must_stop_cl = must_stop.clone();
        let name_cl = name.clone();
        let conn = self.connection.clone();
        let bus_name_cl = bus_name.clone();
        log::debug!("Spawning event loop for MPRIS player {name}");
        std::thread::spawn(move || {
            if let Err(err) = Self::event_loop(conn, bus_name_cl, name_cl, evt_tx, must_stop_cl) {
                log::error!("MPRIS Player event loop: {err}");
            }
        });

        let evt_tx = self.evt_tx.clone();
        let must_stop_cl = must_stop.clone();
        let conn = self.connection.clone();
        log::debug!("Spawning progress loop for MPRIS player {name}");
        std::thread::spawn(move || {
            if let Err(err) = Self::progress_loop(conn, bus_name, evt_tx, must_stop_cl) {
                log::error!("MPRIS Player progress loop: {err}");
            }
        });

        must_stop
    }

    fn event_loop(
        connection: zbus::Connection,
        bus_name: zbus::names::OwnedBusName,
        name: Arc<str>,
        evt_tx: channel::Sender<Event>,
        stopper: Arc<AtomicBool>,
    ) -> Result<(), Error> {
        use futures_util::StreamExt;
        use std::collections::HashMap;

        let player = zbus::block_on(Player::new(&connection, bus_name.clone()))?;

        evt_tx.send(Event::PlayerSpawned(name))?;

        // PropertiesChanged is emitted on org.freedesktop.DBus.Properties, not on the
        // MPRIS player interface. A proxy for the wrong interface never matches the signal.
        let props_proxy = zbus::block_on(zbus::Proxy::new(
            &connection,
            bus_name,
            MPRIS_OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
        ))?;

        let mut stream = zbus::block_on(props_proxy.receive_signal("PropertiesChanged"))?;

        loop {
            if stopper.load(Ordering::Acquire) {
                break;
            }

            let msg = match zbus::block_on(stream.next()) {
                Some(msg) => msg,
                None => break,
            };

            let body = msg.body();
            let (interface_name, changed, invalidated): (
                String,
                HashMap<String, zbus::OwnedVariant>,
                Vec<String>,
            ) = match body.deserialize() {
                Ok(data) => data,
                Err(err) => {
                    log::error!("MPRIS signal body error: {err}");
                    continue;
                }
            };

            if interface_name != MPRIS_PLAYER_INTERFACE {
                continue;
            }

            // Some players invalidate Metadata instead of sending the new value.
            // Fetch on demand in both cases: the D-Bus roundtrip gives the player
            // time to finish writing temporary cover art files.
            if (invalidated.iter().any(|p| p == "Metadata") || changed.contains_key("Metadata"))
                && let Ok(meta) = zbus::block_on(player.metadata())
            {
                let _ = evt_tx.send(ctrl_surf::Track::from(meta).into());
            }

            for (property, value) in &changed {
                match property.as_str() {
                    "PlaybackStatus" => {
                        if let Ok(status_str) = value.downcast_ref::<&str>() {
                            let status = match status_str.to_lowercase().as_str() {
                                "playing" => PlaybackStatus::Playing,
                                "paused" => PlaybackStatus::Paused,
                                "stopped" => PlaybackStatus::Stopped,
                                _ => continue,
                            };
                            if status == PlaybackStatus::Playing
                                && let Ok(caps) = Self::get_caps(&player)
                            {
                                let _ = evt_tx.send(Event::Caps(caps));
                            }
                            let _ = evt_tx.send(status.into());
                        }
                    }
                    "Metadata" => {}
                    "Volume" => {
                        if let Ok(vol) = value.downcast_ref::<f64>() {
                            if vol > f64::EPSILON {
                                let _ = evt_tx.send(ctrl_surf::event::Mixer::Volume(vol).into());
                            } else {
                                let _ = evt_tx.send(ctrl_surf::event::Mixer::Mute.into());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    fn progress_loop(
        connection: zbus::Connection,
        bus_name: zbus::names::OwnedBusName,
        evt_tx: channel::Sender<Event>,
        stopper: Arc<AtomicBool>,
    ) -> Result<(), Error> {
        let player = zbus::block_on(Player::new(&connection, bus_name))?;

        let mut last_pos = Duration::MAX;
        loop {
            if stopper.load(Ordering::Acquire) {
                break;
            }

            std::thread::sleep(PROGRESS_INTERVAL);

            match zbus::block_on(player.position()) {
                Ok(Some(pos)) => {
                    let dur = Duration::from_micros(pos.as_micros().max(0) as u64);
                    if last_pos != dur {
                        let _ = evt_tx.send(ctrl_surf::event::Data::Position(dur).into());
                        last_pos = dur;
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = evt_tx.send(ctrl_surf::event::Transport::Stop.into());
                    break;
                }
            }
        }

        Ok(())
    }
}

impl Drop for Players {
    fn drop(&mut self) {
        self.watcher_stop.store(true, Ordering::Release);
    }
}

impl From<Metadata> for ctrl_surf::Track {
    fn from(meta: Metadata) -> Self {
        let artist = meta
            .artists()
            .and_then(|artists| artists.first().map(|artist| Arc::from(artist.as_str())));

        let image_url = meta.art_url().map(Arc::from);
        log::debug!("Metadata art_url: {image_url:?}");

        let duration = meta.length().map(|d| {
            let micros = d.as_micros();
            if micros >= 0 {
                Duration::from_micros(micros as u64)
            } else {
                Duration::ZERO
            }
        });

        ctrl_surf::Track {
            artist,
            album: meta.album().map(Arc::from),
            title: meta.title().map(Arc::from),
            duration,
            image_url,
        }
    }
}
