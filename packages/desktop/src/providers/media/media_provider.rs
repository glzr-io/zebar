use std::{
  collections::{HashMap, HashSet},
  time::Duration,
};

use anyhow::Context;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use crossbeam::channel::{unbounded, Receiver, Sender};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use windows::{
  Foundation::{EventRegistrationToken, TypedEventHandler},
  Media::Control::{
    GlobalSystemMediaTransportControlsSession as GsmtcSession,
    GlobalSystemMediaTransportControlsSessionManager as GsmtcManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as GsmtcPlaybackStatus,
  },
  Storage::Streams::{DataReader, IRandomAccessStreamReference},
};

use crate::providers::{
  CommonProviderState, MediaFunction, Provider, ProviderFunction,
  ProviderFunctionResponse, ProviderInputMsg, RuntimeType,
};

const MAX_THUMBNAIL_SIZE_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MediaProviderConfig {}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaOutput {
  pub current_session: Option<MediaSession>,
  pub all_sessions: Vec<MediaSession>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSession {
  pub session_id: String,
  pub title: Option<String>,
  pub subtitle: Option<String>,
  pub artist: Option<String>,
  pub album_title: Option<String>,
  pub album_artist: Option<String>,
  pub track_number: u32,
  pub album_track_count: i32,
  pub thumbnail: Option<String>,
  pub start_time: u64,
  pub end_time: u64,
  pub position: u64,
  pub is_playing: bool,
  pub is_next_enabled: bool,
  pub is_previous_enabled: bool,
  pub is_current_session: bool,
}

impl Default for MediaSession {
  fn default() -> Self {
    Self {
      session_id: "".to_string(),
      title: None,
      subtitle: None,
      artist: None,
      album_title: None,
      album_artist: None,
      track_number: 0,
      album_track_count: 0,
      thumbnail: None,
      start_time: 0,
      end_time: 0,
      position: 0,
      is_playing: false,
      is_next_enabled: false,
      is_previous_enabled: false,
      is_current_session: false,
    }
  }
}

/// Events that can be emitted from media session state changes.
#[derive(Debug)]
enum MediaSessionEvent {
  SessionAddOrRemove,
  CurrentSessionChanged,
  TimelineRefresh,
  PlaybackInfoChanged(String),
  MediaPropertiesChanged(String),
  TimelinePropertiesChanged(String),
}

/// Holds event registration tokens for media session callbacks.
///
/// These need to be cleaned up when the session changes.
#[derive(Debug)]
struct EventTokens {
  playback: EventRegistrationToken,
  properties: EventRegistrationToken,
  timeline: EventRegistrationToken,
}

/// Holds the state of a media session.
#[derive(Debug)]
struct SessionState {
  session: GsmtcSession,
  tokens: EventTokens,
  output: MediaSession,
}

pub struct MediaProvider {
  common: CommonProviderState,
  current_session_id: Option<String>,
  session_states: HashMap<String, SessionState>,
  event_sender: Sender<MediaSessionEvent>,
  event_receiver: Receiver<MediaSessionEvent>,
}

impl MediaProvider {
  pub fn new(
    _config: MediaProviderConfig,
    common: CommonProviderState,
  ) -> MediaProvider {
    let (event_sender, event_receiver) = unbounded();

    Self {
      common,
      current_session_id: None,
      session_states: HashMap::new(),
      event_sender,
      event_receiver,
    }
  }

  /// Main entry point that sets up the media session manager and runs the
  /// event loop.
  fn create_session_manager(&mut self) -> anyhow::Result<()> {
    debug!("Getting media session manager.");
    let manager = GsmtcManager::RequestAsync()?.get()?;

    self.register_session_change_callbacks(&manager)?;
    self.update_session_states(&manager)?;
    self.update_current_session(&manager)?;

    // Emit initial output.
    self.emit_output();

    // Create a ticker that fires every 5 seconds. GSMTC timeline
    // properties normally only update when the end or start position
    // changes, so we manually re-fetch them periodically to update the
    // current position.
    let timeline_interval =
      crossbeam::channel::tick(Duration::from_secs(5));

    loop {
      crossbeam::select! {
        recv(self.event_receiver) -> event => {
          if let Ok(event) = event {
            debug!("Got media session event: {:?}", event);

            if let Err(err) = self.handle_event(event, &manager) {
              warn!("Error handling media session event: {}", err);
            }
          }
        }
        recv(timeline_interval) -> _ => {
          if let Err(err) = self.handle_event(
            MediaSessionEvent::TimelineRefresh,
            &manager,
          ) {
            warn!("Error handling timeline refresh: {}", err);
          }
        }
        recv(self.common.input.sync_rx) -> input => {
          match input {
            Ok(ProviderInputMsg::Stop) => {
              break;
            }
            Ok(ProviderInputMsg::Function(
              ProviderFunction::Media(media_function),
              sender,
            )) => {
              let res = self.handle_function(media_function).map_err(|err| err.to_string());
              sender.send(res).unwrap();
            }
            _ => {}
          }
        }
      }
    }

    Ok(())
  }

  /// Handles a media session event.
  fn handle_event(
    &mut self,
    event: MediaSessionEvent,
    manager: &GsmtcManager,
  ) -> anyhow::Result<()> {
    match event {
      MediaSessionEvent::CurrentSessionChanged => {
        self.update_current_session(manager)?;
      }
      MediaSessionEvent::SessionAddOrRemove => {
        self.update_session_states(manager)?;
      }
      MediaSessionEvent::TimelineRefresh => {
        // Update timeline properties for all playing sessions.
        for session_state in self.session_states.values_mut() {
          if session_state.output.is_playing {
            Self::update_timeline_properties(
              &mut session_state.output,
              &session_state.session,
            )?;
          }
        }
      }
      MediaSessionEvent::PlaybackInfoChanged(id) => {
        if let Some(session_state) = self.session_states.get_mut(&id) {
          Self::update_playback_info(
            &mut session_state.output,
            &session_state.session,
          )?;
        }
      }
      MediaSessionEvent::MediaPropertiesChanged(id) => {
        if let Some(session_state) = self.session_states.get_mut(&id) {
          Self::update_media_properties(
            &mut session_state.output,
            &session_state.session,
          )?;
        }
      }
      MediaSessionEvent::TimelinePropertiesChanged(id) => {
        if let Some(session_state) = self.session_states.get_mut(&id) {
          Self::update_timeline_properties(
            &mut session_state.output,
            &session_state.session,
          )?;
        }
      }
    }

    // Emit new output after handling the event.
    self.emit_output();

    Ok(())
  }

  /// Handles an incoming media provider function call.
  fn handle_function(
    &mut self,
    function: MediaFunction,
  ) -> anyhow::Result<ProviderFunctionResponse> {
    let args = match &function {
      MediaFunction::Play(args)
      | MediaFunction::Pause(args)
      | MediaFunction::TogglePlayPause(args)
      | MediaFunction::Next(args)
      | MediaFunction::Previous(args) => args,
    };

    // Get target session - use specified ID or current session.
    let session_state = if let Some(id) = &args.session_id {
      self
        .session_states
        .get(id)
        .context("Specified session not found.")?
    } else {
      self
        .current_session_id
        .as_ref()
        .and_then(|id| self.session_states.get(id))
        .context("No active session.")?
    };

    match function {
      MediaFunction::Play(_) => {
        session_state.session.TryPlayAsync()?.get()?;
      }
      MediaFunction::Pause(_) => {
        session_state.session.TryPauseAsync()?.get()?;
      }
      MediaFunction::TogglePlayPause(_) => {
        session_state.session.TryTogglePlayPauseAsync()?.get()?;
      }
      MediaFunction::Next(_) => {
        session_state.session.TrySkipNextAsync()?.get()?;
      }
      MediaFunction::Previous(_) => {
        session_state.session.TrySkipPreviousAsync()?.get()?;
      }
    };

    Ok(ProviderFunctionResponse::Null)
  }

  /// Registers event callbacks with the session manager.
  ///
  /// - `CurrentSessionChanged`: for when the active media session changes
  ///   (e.g. when switching between media players).
  /// - `SessionAddOrRemove`: for when the list of available media sessions
  ///   changes (e.g. when a media player is opened or closed).
  fn register_session_change_callbacks(
    &self,
    manager: &GsmtcManager,
  ) -> anyhow::Result<()> {
    // Handler for current session changes.
    manager.CurrentSessionChanged(&TypedEventHandler::new({
      let sender = self.event_sender.clone();
      move |_, _| {
        sender
          .send(MediaSessionEvent::CurrentSessionChanged)
          .unwrap();
        Ok(())
      }
    }))?;

    // Handler for a session is added or removed.
    manager.SessionsChanged(&TypedEventHandler::new({
      let sender = self.event_sender.clone();
      move |_, _| {
        sender.send(MediaSessionEvent::SessionAddOrRemove).unwrap();
        Ok(())
      }
    }))?;

    Ok(())
  }

  /// Updates the state of all media sessions.
  fn update_session_states(
    &mut self,
    manager: &GsmtcManager,
  ) -> anyhow::Result<()> {
    let sessions = manager.GetSessions()?;
    let mut found_ids: HashSet<String> = HashSet::new();

    // Handle new sessions and track existing sessions to detect removals.
    for session in sessions {
      let session_id = session.SourceAppUserModelId()?.to_string();
      found_ids.insert(session_id.clone());

      if !self.session_states.contains_key(&session_id) {
        debug!("New media session detected: {}", session_id);

        let session_state = SessionState {
          tokens: self
            .register_session_callbacks(&session, &session_id)?,
          output: Self::to_media_session_output(&session, &session_id)?,
          session,
        };

        self.session_states.insert(session_id, session_state);
      }
    }

    let removed_ids = self
      .session_states
      .keys()
      .filter(|id| !found_ids.contains(*id))
      .cloned()
      .collect::<Vec<String>>();

    // Remove sessions that no longer exist.
    for session_id in &removed_ids {
      if let Some(session_state) = self.session_states.remove(session_id) {
        debug!("Media session ended: {}", session_id);
        Self::remove_session_listeners(
          &session_state.session,
          &session_state.tokens,
        );
      }
    }

    Ok(())
  }

  /// Updates the current media session ID and marks the correct session as
  /// the current one.
  fn update_current_session(
    &mut self,
    manager: &GsmtcManager,
  ) -> anyhow::Result<()> {
    self.current_session_id = manager
      .GetCurrentSession()
      .ok()
      .and_then(|session| session.SourceAppUserModelId().ok())
      .map(|session_id| session_id.to_string());

    for (session_id, state) in self.session_states.iter_mut() {
      state.output.is_current_session =
        Some(session_id) == self.current_session_id.as_ref();
    }

    Ok(())
  }

  /// Registers event callbacks for media session state changes.
  ///
  /// Returns tokens needed for cleanup when the session ends.
  fn register_session_callbacks(
    &self,
    session: &GsmtcSession,
    session_id: &str,
  ) -> anyhow::Result<EventTokens> {
    Ok(EventTokens {
      playback: session.PlaybackInfoChanged(&TypedEventHandler::new({
        let sender = self.event_sender.clone();
        let session_id = session_id.to_string();
        move |_, _| {
          sender
            .send(MediaSessionEvent::PlaybackInfoChanged(
              session_id.clone(),
            ))
            .unwrap();

          Ok(())
        }
      }))?,
      properties: session.MediaPropertiesChanged(
        &TypedEventHandler::new({
          let sender = self.event_sender.clone();
          let session_id = session_id.to_string();
          move |_, _| {
            sender
              .send(MediaSessionEvent::MediaPropertiesChanged(
                session_id.clone(),
              ))
              .unwrap();

            Ok(())
          }
        }),
      )?,
      timeline: session.TimelinePropertiesChanged(
        &TypedEventHandler::new({
          let sender = self.event_sender.clone();
          let session_id = session_id.to_string();
          move |_, _| {
            sender
              .send(MediaSessionEvent::TimelinePropertiesChanged(
                session_id.clone(),
              ))
              .unwrap();

            Ok(())
          }
        }),
      )?,
    })
  }

  /// Cleans up event listeners from the given session.
  fn remove_session_listeners(
    session: &GsmtcSession,
    tokens: &EventTokens,
  ) {
    let _ = session.RemovePlaybackInfoChanged(tokens.playback);
    let _ = session.RemoveMediaPropertiesChanged(tokens.properties);
    let _ = session.RemoveTimelinePropertiesChanged(tokens.timeline);
  }

  /// Emits a `MediaOutput` update through the provider's emitter.
  ///
  /// Note that at times, GSMTC can have a valid session, but return empty
  /// string for all media properties.
  fn emit_output(&mut self) {
    let current_session = self
      .current_session_id
      .as_ref()
      .and_then(|id| self.session_states.get(id))
      .map(|state| state.output.clone());

    let all_sessions = self
      .session_states
      .values()
      .map(|state| state.output.clone())
      .collect();

    self.common.emitter.emit_output_cached(Ok(MediaOutput {
      current_session,
      all_sessions,
    }));
  }

  /// Creates a `MediaSession` from a Windows media session.
  fn to_media_session_output(
    session: &GsmtcSession,
    session_id: &str,
  ) -> anyhow::Result<MediaSession> {
    let mut session_output = MediaSession::default();

    session_output.session_id = session_id.to_string();
    Self::update_media_properties(&mut session_output, session)?;
    Self::update_timeline_properties(&mut session_output, session)?;
    Self::update_playback_info(&mut session_output, session)?;

    Ok(session_output)
  }

  /// Updates media metadata properties in a `MediaSession`.
  fn update_media_properties(
    session_output: &mut MediaSession,
    session: &GsmtcSession,
  ) -> anyhow::Result<()> {
    let properties = session.TryGetMediaPropertiesAsync()?.get()?;

    let title = properties.Title()?.to_string();
    let subtitle = properties.Subtitle()?.to_string();
    let artist = properties.Artist()?.to_string();
    let album_title = properties.AlbumTitle()?.to_string();
    let album_artist = properties.AlbumArtist()?.to_string();

    session_output.title = (!title.is_empty()).then_some(title);
    session_output.subtitle = (!subtitle.is_empty()).then_some(subtitle);
    session_output.artist = (!artist.is_empty()).then_some(artist);
    session_output.album_title =
      (!album_title.is_empty()).then_some(album_title);
    session_output.album_artist =
      (!album_artist.is_empty()).then_some(album_artist);
    session_output.track_number = properties.TrackNumber()? as u32;
    session_output.album_track_count = properties.AlbumTrackCount()?;
    session_output.thumbnail = match properties.Thumbnail() {
      Ok(thumbnail) => match Self::read_thumbnail(&thumbnail) {
        Ok(thumbnail) => thumbnail,
        Err(error) => {
          warn!("Failed to read media thumbnail: {}", error);
          None
        }
      },
      Err(error) => {
        warn!("Failed to retrieve media thumbnail: {}", error);
        None
      }
    };

    Ok(())
  }

  fn read_thumbnail(
    thumbnail: &IRandomAccessStreamReference,
  ) -> anyhow::Result<Option<String>> {
    let stream = thumbnail.OpenReadAsync()?.get()?;
    let size = stream.Size()?;
    if size == 0 {
      return Ok(None);
    }
    if size > MAX_THUMBNAIL_SIZE_BYTES {
      warn!("Skipping media thumbnail larger than 1 MiB.");
      return Ok(None);
    }

    let content_type = stream.ContentType()?.to_string();
    if !content_type.starts_with("image/") {
      return Ok(None);
    }

    let reader = DataReader::CreateDataReader(&stream)?;
    reader.LoadAsync(size as u32)?.get()?;
    let mut bytes = vec![0; size as usize];
    reader.ReadBytes(&mut bytes)?;

    Ok(Some(format!(
      "data:{content_type};base64,{}",
      BASE64.encode(bytes)
    )))
  }

  /// Updates timeline properties (position/duration) in a `MediaSession`.
  fn update_timeline_properties(
    session_output: &mut MediaSession,
    session: &GsmtcSession,
  ) -> anyhow::Result<()> {
    let properties = session.GetTimelineProperties()?;

    session_output.start_time =
      properties.StartTime()?.Duration as u64 / 10_000_000;
    session_output.end_time =
      properties.EndTime()?.Duration as u64 / 10_000_000;
    session_output.position =
      properties.Position()?.Duration as u64 / 10_000_000;

    Ok(())
  }

  /// Updates playback info in a `MediaSession`.
  fn update_playback_info(
    session_output: &mut MediaSession,
    session: &GsmtcSession,
  ) -> anyhow::Result<()> {
    let info = session.GetPlaybackInfo()?;

    session_output.is_playing =
      info.PlaybackStatus()? == GsmtcPlaybackStatus::Playing;

    let controls = info.Controls()?;
    session_output.is_next_enabled = controls.IsNextEnabled()?;
    session_output.is_previous_enabled = controls.IsPreviousEnabled()?;

    Ok(())
  }
}

impl Drop for MediaProvider {
  fn drop(&mut self) {
    for session_state in self.session_states.values() {
      Self::remove_session_listeners(
        &session_state.session,
        &session_state.tokens,
      );
    }
  }
}

impl Provider for MediaProvider {
  fn runtime_type(&self) -> RuntimeType {
    RuntimeType::Sync
  }

  fn start_sync(&mut self) {
    if let Err(err) = self.create_session_manager() {
      self.common.emitter.emit_output::<MediaOutput>(Err(err));
    }
  }
}
