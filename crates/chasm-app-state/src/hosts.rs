//! Multi-host registry and persistent remote server registrations.
//!
//! Every daemon the app talks to—the mandatory [`HostId::Local`] daemon and
//! zero or more [`HostId::Remote`] servers—owns its own [`SyncHub`],
//! [`Actions`], drafts, leases, connection/identity state, and workspace state.
//! Views capture a [`HostHandle`] when opened and keep routing through it even
//! after focus moves to another host.
//!
//! Remote registrations persist in [`SERVERS_FILE`] inside the local channel's
//! data directory, written atomically. Missing files mean zero remotes and are
//! not created during local-only startup. Malformed or unsupported files leave
//! local startup working and are never overwritten automatically.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::remote_launch::LaunchChoice;
use chasm_client::ssh::{
    AliasOutcome, AliasRegistry, HostIdentity, SshConfig, SshConnector, SshHandle, SshOptions,
    SshTransport,
};
use chasm_client::tunnel::PortForwarder;
use chasm_client::{ConnState, Connector, IdentityMismatch, Incompatible};
use chasm_core::channel::ChannelPaths;
use chasm_model::ActionId;
use chasm_protocol::{LaunchRequestId, MachineCall, Refusal, Topic};
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Global, Subscription, Window};
use serde_json::{Value, json};

use crate::actions::Actions;
use crate::remote_ports::Forwards;
use crate::servers::{ServerRunner, SshServerRunner};
use crate::sync::{Lease, SyncHub};

mod closing;
mod id;
mod known;
mod record;
mod relay;
mod remote_update;
mod uninstall;

pub use id::{HostId, Hosted, ServerId};
use record::ServersFile;
pub use record::{Causes, FailedLaunch, PendingLaunch, ServerRecord};
pub(crate) use remote_update::is_outdated;
pub use remote_update::{RemoteUpdate, RemoteUpdatePhase, UpdateHint};
pub use uninstall::Uninstall;

/// File name in the local channel's data directory.
pub const SERVERS_FILE: &str = "servers.json";
/// On-disk schema version for [`SERVERS_FILE`].
const SERVERS_VERSION: u32 = 1;
/// Shared deadline when saving drafts across all hosts before closing.
const CLOSE_WAIT: Duration = Duration::from_secs(3);

/// Clonable capability binding a view or callback to exactly one host's
/// [`SyncHub`] and [`Actions`].
#[derive(Clone)]
pub struct HostHandle {
    id: HostId,
    hub: Entity<SyncHub>,
    actions: Entity<Actions>,
    revoked: Arc<AtomicBool>,
}

impl HostHandle {
    pub fn id(&self) -> &HostId {
        &self.id
    }

    pub fn hub(&self) -> &Entity<SyncHub> {
        &self.hub
    }

    pub fn actions(&self) -> &Entity<Actions> {
        &self.actions
    }

    /// Returns `true` after a remote host entry has been removed from the
    /// registry so stale async callbacks can drop without mutating anything.
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }
}

/// Why the server `name` can't be used while its status is
/// [`HostStatus::InUse`], and what to do about it.
pub fn in_use_text(name: &str) -> String {
    format!(
        "Chasm on another computer or in another window is connected to {name}. Disconnect it \
         there, then reconnect."
    )
}

/// Effective connection and identity status for one host entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostStatus {
    ExplicitlyDisconnected,
    IdentityMismatch(IdentityMismatch),
    /// Another app, on this computer or another one, is connected to the
    /// host's chasmd, which takes one at a time.
    InUse,
    Incompatible(Incompatible),
    CrashLoop {
        detail: String,
    },
    Ready,
    Synchronizing,
    Connecting,
    Unavailable,
}

impl HostStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    pub fn from_hub(hub: &SyncHub) -> Self {
        Self::from_state(hub.state())
    }

    pub fn from_state(state: &crate::sync::state::SyncState) -> Self {
        if state.explicitly_disconnected() {
            return Self::ExplicitlyDisconnected;
        }
        if let Some(mismatch) = state.identity_mismatch() {
            return Self::IdentityMismatch(mismatch.clone());
        }
        match state.conn() {
            ConnState::Incompatible(Incompatible::Refused(Refusal::UiLocked {})) => Self::InUse,
            ConnState::Incompatible(reason) => Self::Incompatible(reason.clone()),
            ConnState::CrashLoop { detail } => Self::CrashLoop {
                detail: detail.clone(),
            },
            ConnState::Ready if state.daemon_ready() => Self::Ready,
            // Each automatic attempt would otherwise read as a change.
            ConnState::Connecting | ConnState::Negotiating if state.lost() => Self::Unavailable,
            ConnState::Ready | ConnState::Synchronizing | ConnState::Negotiating => {
                Self::Synchronizing
            }
            ConnState::Connecting => Self::Connecting,
            ConnState::Disconnected if state.locked() && !state.lost() => Self::Connecting,
            ConnState::Disconnected => Self::Unavailable,
        }
    }
}

/// One registered host daemon and all application-lifetime resources it owns.
pub struct HostEntry {
    handle: HostHandle,
    channel: String,
    record: Option<ServerRecord>,
    ssh: Option<SshHandle>,
    config_error: Option<String>,
    last_connection: u64,
    last_status: HostStatus,
    /// Why connecting failed, as last told.
    last_error: Option<String>,
    /// The record's `known_causes` changed since they were written.
    causes_unsaved: bool,
    /// When its connection last ended in this run; Unix milliseconds.
    went_ms: Option<i64>,
    remote_update: RemoteUpdate,
    uninstall: Uninstall,
    /// Opens the server's ports on this machine; `None` for this one.
    forwards: Option<Arc<dyn Forwards>>,
    /// Keeps the machine's `Index` for calls on it, also with no window open.
    /// `None` in tests that don't ask for it: without a snapshot it would
    /// keep their hubs from acting.
    _index: Option<Lease>,
    _subs: Vec<Subscription>,
}

impl HostEntry {
    /// Until when what the app shows of a server that is away was known to
    /// be so.
    pub fn known_until(&self) -> Option<i64> {
        self.went_ms
            .or_else(|| self.record.as_ref()?.last_synced_ms)
    }

    pub fn handle(&self) -> HostHandle {
        self.handle.clone()
    }

    pub fn hub(&self) -> &Entity<SyncHub> {
        &self.handle.hub
    }

    pub fn record(&self) -> Option<&ServerRecord> {
        self.record.as_ref()
    }

    /// Why the server can't be connected to while its status is
    /// [`HostStatus::Unavailable`], if that is known.
    pub fn offline_reason(&self, cx: &App) -> Option<String> {
        if self.status(cx) != HostStatus::Unavailable {
            return None;
        }
        (self.config_error.as_deref())
            .or_else(|| self.handle.hub.read(cx).state().error())
            .map(str::to_owned)
    }

    pub fn status(&self, cx: &App) -> HostStatus {
        HostStatus::from_hub(self.handle.hub.read(cx))
    }

    /// What opens the server's ports on this machine.
    pub fn forwards(&self) -> Option<Arc<dyn Forwards>> {
        self.forwards.clone()
    }

    /// What the registry is doing about the server's version.
    pub fn remote_update(&self) -> &RemoteUpdate {
        &self.remote_update
    }

    /// Where uninstalling Chasm from the server is.
    pub fn uninstall(&self) -> &Uninstall {
        &self.uninstall
    }

    fn end_forwards(&self) {
        if let Some(forwards) = &self.forwards {
            forwards.end();
        }
    }

    pub fn display_name(&self) -> &str {
        match &self.record {
            Some(record) => &record.display_name,
            None => local_display_name(),
        }
    }
}

/// The platform-appropriate display name for the local machine.
pub fn local_display_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "This Mac"
    } else {
        "This machine"
    }
}

/// [`local_display_name`] within a sentence.
pub fn local_name_in_text() -> &'static str {
    if cfg!(target_os = "macos") {
        "this Mac"
    } else {
        "this machine"
    }
}

/// Change events emitted by [`HostRegistry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostChange {
    Added(HostId),
    Removed(HostId),
    Updated(HostId),
    Replaced(HostId),
    Reconnected { host: HostId, connection: u64 },
}

impl EventEmitter<HostChange> for HostRegistry {}

struct GlobalHosts(Entity<HostRegistry>);

impl Global for GlobalHosts {}

/// Manages the mandatory [`HostId::Local`] entry and zero or more attached
/// [`HostId::Remote`] server entries.
pub struct HostRegistry {
    local: HostEntry,
    remotes: BTreeMap<ServerId, HostEntry>,
    store: Option<ServersFile>,
    /// Tracks pinned `(store_id, channel)` identities so aliases resolving to
    /// the same store are deduplicated.
    aliases: AliasRegistry,
    /// Reaches servers over SSH to update them; `None` updates nothing.
    server_runner: Option<Arc<dyn ServerRunner>>,
    /// The last remote update operation started, so a result of one the
    /// registry no longer awaits is dropped.
    next_update_op: u64,
    /// What machines were asked to do and haven't answered.
    asked: relay::AllAsked,
    #[cfg(any(test, feature = "test-support"))]
    offline: bool,
}

impl HostRegistry {
    /// Starts the local daemon connection, loads saved remote servers from
    /// `paths.data_dir/servers.json`, attaches each remote entry (paused if
    /// `explicitly_disconnected`), and installs the registry as a GPUI global.
    pub fn init(paths: ChannelPaths, cx: &mut App) -> Entity<Self> {
        Self::init_with_local(paths, None, cx)
    }

    /// Like [`Self::init`], reusing a local daemon connection already started
    /// with [`SyncHub::prestart_local`].
    pub fn init_with_local(
        paths: ChannelPaths,
        prestarted: Option<crate::sync::PrestartedLocal>,
        cx: &mut App,
    ) -> Entity<Self> {
        let local_channel = paths.channel.to_string();
        let local_hub = match prestarted {
            Some(local) => SyncHub::from_prestarted(local, cx),
            None => SyncHub::start_local(paths.clone(), cx),
        };
        let local_actions = Actions::start(HostId::Local, local_hub.clone(), cx);
        let mut store = ServersFile::new(&paths.data_dir);
        let saved = store.load();
        let registry = cx.new(|cx| {
            let local = build_entry(
                HostId::Local,
                local_channel,
                local_hub,
                local_actions,
                None,
                None,
                None,
                cx,
            );
            let mut this = Self {
                local,
                remotes: BTreeMap::new(),
                store: Some(store),
                aliases: AliasRegistry::new(),
                server_runner: Some(Arc::new(SshServerRunner::new(paths.data_dir.clone()))),
                next_update_op: 0,
                asked: Default::default(),
                #[cfg(any(test, feature = "test-support"))]
                offline: false,
            };
            for record in saved {
                this.attach_saved_remote(record, cx);
            }
            // When each server was last heard from is kept in memory only.
            cx.on_app_quit(|this: &mut Self, _| {
                let _ = this.persist();
                async {}
            })
            .detach();
            this
        });
        cx.set_global(GlobalHosts(registry.clone()));
        registry
    }

    /// Installs an offline local-only registry with no disk persistence, for
    /// deterministic GPUI tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn init_offline(cx: &mut App) -> Entity<Self> {
        Self::init_offline_in(None, cx)
    }

    /// Installs an offline local-only registry backed by `store_dir`, for
    /// deterministic restart/recovery tests. Saved remotes stay offline with
    /// no background SSH threads.
    #[cfg(any(test, feature = "test-support"))]
    pub fn init_offline_in_dir(store_dir: &Path, cx: &mut App) -> Entity<Self> {
        let hub = SyncHub::new_offline(HostId::Local, "test".to_owned(), cx);
        let actions = Actions::start(HostId::Local, hub.clone(), cx);
        let mut store = ServersFile::new(store_dir);
        let saved = store.load();
        let registry = cx.new(|cx| {
            let local = build_entry(
                HostId::Local,
                "test".to_owned(),
                hub,
                actions,
                None,
                None,
                None,
                cx,
            );
            let mut this = Self {
                local,
                remotes: BTreeMap::new(),
                store: Some(store),
                aliases: AliasRegistry::new(),
                server_runner: None,
                next_update_op: 0,
                asked: Default::default(),
                offline: true,
            };
            for record in saved {
                let _ = this.attach_remote_offline(record, cx);
            }
            this
        });
        cx.set_global(GlobalHosts(registry.clone()));
        registry
    }

    /// Installs an offline local-only registry backed by `store_dir` with no
    /// background sync threads, for deterministic persistence tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn init_offline_in(store_dir: Option<&Path>, cx: &mut App) -> Entity<Self> {
        let hub = SyncHub::new_offline(HostId::Local, "test".to_owned(), cx);
        let actions = Actions::start(HostId::Local, hub.clone(), cx);
        let mut store = store_dir.map(ServersFile::new);
        let saved = store.as_mut().map(ServersFile::load).unwrap_or_default();
        let registry = cx.new(|cx| {
            let local = build_entry(
                HostId::Local,
                "test".to_owned(),
                hub,
                actions,
                None,
                None,
                None,
                cx,
            );
            let mut this = Self {
                local,
                remotes: BTreeMap::new(),
                store,
                aliases: AliasRegistry::new(),
                server_runner: None,
                next_update_op: 0,
                asked: Default::default(),
                offline: true,
            };
            for record in saved {
                let _ = this.attach_remote_offline(record, cx);
            }
            this
        });
        cx.set_global(GlobalHosts(registry.clone()));
        registry
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalHosts>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalHosts>().map(|g| g.0.clone())
    }

    pub fn local(&self) -> HostHandle {
        self.local.handle()
    }

    pub fn get(&self, id: &HostId) -> Option<HostHandle> {
        self.entry(id).map(HostEntry::handle)
    }

    pub fn entry(&self, id: &HostId) -> Option<&HostEntry> {
        match id {
            HostId::Local => Some(&self.local),
            HostId::Remote(server_id) => self.remotes.get(server_id),
        }
    }

    /// Returns all host handles with [`HostId::Local`] first.
    pub fn handles(&self) -> Vec<HostHandle> {
        let mut out = Vec::with_capacity(1 + self.remotes.len());
        out.push(self.local.handle());
        out.extend(self.remotes.values().map(HostEntry::handle));
        out
    }

    /// Returns all host IDs with [`HostId::Local`] first.
    pub fn host_ids(&self) -> Vec<HostId> {
        let mut out = Vec::with_capacity(1 + self.remotes.len());
        out.push(HostId::Local);
        out.extend(self.remotes.keys().cloned().map(HostId::Remote));
        out
    }

    pub fn remotes(&self) -> impl Iterator<Item = (&ServerId, &HostEntry)> {
        self.remotes.iter()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn remote_count(&self) -> usize {
        self.remotes.len()
    }

    pub fn is_multi_host(&self) -> bool {
        !self.remotes.is_empty()
    }

    pub fn host_display_name<'a>(&'a self, id: &'a HostId) -> &'a str {
        if let Some(entry) = self.entry(id) {
            entry.display_name()
        } else {
            match id {
                HostId::Local => local_display_name(),
                HostId::Remote(srv) => srv.as_str(),
            }
        }
    }

    /// Updates the persisted `last_activity_seq` without emitting a
    /// `HostChange::Updated` redraw storm when only the cursor advanced.
    pub fn set_activity_cursor_quiet(&mut self, id: &ServerId, seq: u64) -> Result<(), String> {
        self.update_record(id, |rec| {
            rec.last_activity_seq = seq;
            Ok(true)
        })?;
        Ok(())
    }

    /// Records the latest fresh sync timestamp in memory without rewriting
    /// `servers.json` on every delta; persisted on reconnect and on quit.
    pub fn note_synced_in_memory(&mut self, id: &ServerId, timestamp_ms: i64) {
        if let Some(record) = self.remotes.get_mut(id).and_then(|e| e.record.as_mut()) {
            record.last_synced_ms = Some(timestamp_ms);
        }
    }

    /// Notes the causes for attention the app knows of now, in memory, and
    /// returns those it knew before.
    pub fn note_causes(&mut self, id: &ServerId, causes: Causes) -> Option<Causes> {
        let entry = self.remotes.get_mut(id)?;
        let known = &mut entry.record.as_mut()?.known_causes;
        let before = known.replace(causes);
        entry.causes_unsaved |= before != *known;
        before
    }

    /// Writes what the app knows of a server it is connected to: the causes
    /// noted, and its activity up to `seq`. An app that is killed has only
    /// what was written.
    pub fn save_known(&mut self, id: &ServerId, seq: Option<u64>) {
        let Some(entry) = self.remotes.get_mut(id) else {
            return;
        };
        let Some(record) = &mut entry.record else {
            return;
        };
        let seq = seq.unwrap_or(0).max(record.last_activity_seq);
        if !entry.causes_unsaved && seq == record.last_activity_seq {
            return;
        }
        record.last_activity_seq = seq;
        let failed = self.persist().is_err();
        if let Some(entry) = self.remotes.get_mut(id) {
            entry.causes_unsaved = failed;
        }
    }

    /// Returns `Some("on <host>")` when multi-host mode is active or `id` is
    /// remote, and `None` in local-only mode so zero-remote UI stays unchanged.
    pub fn host_suffix(&self, id: &HostId) -> Option<String> {
        if self.is_multi_host() || !id.is_local() {
            Some(format!("on {}", self.host_display_name(id)))
        } else {
            None
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_launches_for(&self, id: &ServerId) -> &[PendingLaunch] {
        self.remotes
            .get(id)
            .and_then(|e| e.record.as_ref())
            .map_or(&[], |r| r.pending_launches.as_slice())
    }

    #[allow(dead_code)]
    pub fn load_error(&self) -> Option<&str> {
        self.store.as_ref()?.corrupt_error.as_deref()
    }

    /// Attaches a persisted remote server record using [`SshConnector`]. If
    /// the connector config is invalid, the entry stays dormant and reports
    /// `config_error` without blocking other hosts or discarding the record.
    fn attach_saved_remote(&mut self, record: ServerRecord, cx: &mut Context<Self>) {
        let id = record.id.clone();
        let host_id = HostId::Remote(id.clone());
        let channel = record.channel.clone();
        let paused = record.explicitly_disconnected;
        if let Some(identity) = record.identity() {
            let _ = self.aliases.register(record.destination.clone(), identity);
        }
        let (hub, ssh, config_error) = match SshConnector::new(record.ssh_config()) {
            Ok(connector) => {
                let ssh = connector.handle();
                let hub = SyncHub::start_with_connector(
                    host_id.clone(),
                    channel.clone(),
                    connector,
                    paused,
                    cx,
                );
                if paused {
                    hub.update(cx, |h, cx| h.set_explicitly_disconnected(true, cx));
                }
                (hub, Some(ssh), None)
            }
            Err(err) => {
                let hub = SyncHub::new_offline(host_id.clone(), channel.clone(), cx);
                if paused {
                    hub.update(cx, |h, cx| h.set_explicitly_disconnected(true, cx));
                }
                (hub, None, Some(err))
            }
        };
        let actions = Actions::start(host_id.clone(), hub.clone(), cx);
        let entry = build_entry(
            host_id,
            channel,
            hub,
            actions,
            Some(record),
            ssh,
            config_error,
            cx,
        );
        self.remotes.insert(id, entry);
    }

    /// Registers and attaches a new remote server via [`SshConnector`],
    /// rejecting duplicate IDs, unpinned identities, or duplicate pinned
    /// `(store_id, channel)` identities.
    pub fn attach_remote_ssh(
        &mut self,
        record: ServerRecord,
        cx: &mut Context<Self>,
    ) -> Result<HostHandle, String> {
        chasm_client::bridge::validate_store_id(&record.store_id)
            .map_err(|e| format!("remote server requires a pinned store_id: {e}"))?;
        self.check_unique(&record)?;
        let connector = SshConnector::new(record.ssh_config())?;
        let ssh = connector.handle();
        self.insert_remote(record, Some(ssh), connector, cx)
    }

    /// Attaches an offline remote server entry with no background thread, for
    /// deterministic GPUI tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn attach_remote_offline(
        &mut self,
        record: ServerRecord,
        cx: &mut Context<Self>,
    ) -> Result<HostHandle, String> {
        self.check_unique(&record)?;
        let id = record.id.clone();
        let host_id = HostId::Remote(id.clone());
        let channel = record.channel.clone();
        let paused = record.explicitly_disconnected;
        if let Some(identity) = record.identity() {
            let _ = self.aliases.register(record.destination.clone(), identity);
        }
        let hub = SyncHub::new_offline(host_id.clone(), channel.clone(), cx);
        if paused {
            hub.update(cx, |h, cx| h.set_explicitly_disconnected(true, cx));
        }
        let actions = Actions::start(host_id.clone(), hub.clone(), cx);
        let entry = build_entry(
            host_id.clone(),
            channel,
            hub,
            actions,
            Some(record),
            None,
            None,
            cx,
        );
        let handle = entry.handle();
        self.remotes.insert(id, entry);
        self.persist()?;
        cx.emit(HostChange::Added(host_id));
        cx.notify();
        Ok(handle)
    }

    fn check_unique(&self, record: &ServerRecord) -> Result<(), String> {
        if self.remotes.contains_key(&record.id) {
            return Err(format!("server {} is already registered", record.id));
        }
        if let Some(identity) = record.identity()
            && let Some(existing) = self.aliases.canonical_alias(&identity)
        {
            return Err(format!(
                "server identity ({}, {}) is already registered as {existing}",
                identity.store_id, identity.channel
            ));
        }
        Ok(())
    }

    fn insert_remote(
        &mut self,
        record: ServerRecord,
        ssh: Option<SshHandle>,
        connector: impl Connector,
        cx: &mut Context<Self>,
    ) -> Result<HostHandle, String> {
        let id = record.id.clone();
        let host_id = HostId::Remote(id.clone());
        let channel = record.channel.clone();
        let paused = record.explicitly_disconnected;
        let hub =
            SyncHub::start_with_connector(host_id.clone(), channel.clone(), connector, paused, cx);
        if paused {
            hub.update(cx, |h, cx| h.set_explicitly_disconnected(true, cx));
        }
        let actions = Actions::start(host_id.clone(), hub.clone(), cx);
        let entry = build_entry(
            host_id.clone(),
            channel,
            hub,
            actions,
            Some(record.clone()),
            ssh,
            None,
            cx,
        );
        let handle = entry.handle();
        if let Some(identity) = record.identity() {
            let _ = self.aliases.register(record.destination.clone(), identity);
        }
        self.remotes.insert(id.clone(), entry);
        if let Err(err) = self.persist() {
            self.remotes.remove(&id);
            self.rebuild_aliases();
            return Err(err);
        }
        cx.emit(HostChange::Added(host_id));
        cx.notify();
        Ok(handle)
    }

    /// Removes a remote registration, revoking its handle and pausing its
    /// transport. Local entries cannot be removed. Refuses while unresolved
    /// `pending_launches` exist so uncertain remote launches can still be
    /// reconciled after reconnect. Persists before mutating live state so a
    /// failed write never desynchronizes memory from disk.
    pub fn remove_remote(
        &mut self,
        id: &ServerId,
        cx: &mut Context<Self>,
    ) -> Result<Option<ServerRecord>, String> {
        self.remove_remote_inner(id, false, cx)
    }

    /// Explicitly forgets a remote registration and abandons any unresolved
    /// `pending_launches` tied to its old store. Only call after deliberate
    /// user confirmation (e.g. a wiped or permanently decommissioned server).
    pub fn remove_remote_force(
        &mut self,
        id: &ServerId,
        cx: &mut Context<Self>,
    ) -> Result<Option<ServerRecord>, String> {
        self.remove_remote_inner(id, true, cx)
    }

    fn remove_remote_inner(
        &mut self,
        id: &ServerId,
        abandon_pending_launches: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<ServerRecord>, String> {
        let Some(entry) = self.remotes.get(id) else {
            return Ok(None);
        };
        if !abandon_pending_launches
            && let Some(record) = &entry.record
            && !record.pending_launches.is_empty()
        {
            let count = record.pending_launches.len();
            let noun = if count == 1 { "launch" } else { "launches" };
            return Err(format!(
                "Can't forget {}: {count} pending {noun} must be resolved first.",
                record.display_name
            ));
        }
        let candidate = self.candidate_records(|r| r.id != *id, |_, _| {});
        self.persist_records(&candidate)?;
        let entry = self.remotes.remove(id).expect("checked contains_key");
        entry.handle.revoke();
        entry.end_forwards();
        entry.hub().update(cx, |hub, cx| {
            hub.set_explicitly_disconnected(true, cx);
            hub.pause();
        });
        self.asked_lost(&HostId::Remote(id.clone()), cx);
        self.rebuild_aliases();
        cx.emit(HostChange::Removed(HostId::Remote(id.clone())));
        cx.notify();
        Ok(entry.record)
    }

    /// Looks up a registered remote server by its pinned `(store_id, channel)`.
    pub fn find_by_identity(&self, identity: &HostIdentity) -> Option<(&ServerId, &HostEntry)> {
        self.remotes.iter().find(|(_, entry)| {
            entry.record().and_then(ServerRecord::identity).as_ref() == Some(identity)
        })
    }

    /// Renames a registered remote server without changing its pinned identity
    /// or SSH destination.
    pub fn rename_remote(
        &mut self,
        id: &ServerId,
        display_name: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let trimmed = display_name.trim();
        if trimmed.is_empty() {
            return Err("Display name must not be empty.".to_owned());
        }
        if !self.remotes.contains_key(id) {
            return Err(format!("unknown server {id}"));
        }
        let candidate = self.candidate_records(
            |_| true,
            |rid, rec| {
                if rid == id {
                    rec.display_name = trimmed.to_owned();
                }
            },
        );
        self.persist_records(&candidate)?;
        if let Some(record) = self.remotes.get_mut(id).and_then(|e| e.record.as_mut()) {
            record.display_name = trimmed.to_owned();
        }
        cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
        cx.notify();
        Ok(())
    }

    /// Explicitly re-pairs an existing server registration to a newly
    /// verified `store_id` (and optional remote binary path), replacing its
    /// SSH connector and resuming connection. Refuses while unresolved
    /// `pending_launches` belong to the old store identity.
    pub fn re_pair_remote(
        &mut self,
        id: &ServerId,
        new_store_id: String,
        new_remote_bin: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.re_pair_remote_inner(id, new_store_id, new_remote_bin, false, cx)
    }

    /// Explicitly re-pairs an existing server registration to a newly
    /// verified `store_id`, abandoning unresolved `pending_launches` from the
    /// old store. Only call after deliberate user confirmation.
    pub fn re_pair_remote_force(
        &mut self,
        id: &ServerId,
        new_store_id: String,
        new_remote_bin: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.re_pair_remote_inner(id, new_store_id, new_remote_bin, true, cx)
    }

    fn re_pair_remote_inner(
        &mut self,
        id: &ServerId,
        new_store_id: String,
        new_remote_bin: Option<String>,
        abandon_pending_launches: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        chasm_client::bridge::validate_store_id(&new_store_id)
            .map_err(|e| format!("invalid store_id: {e}"))?;
        let Some(existing) = self.remotes.get(id).and_then(|e| e.record.clone()) else {
            return Err(format!("unknown server {id}"));
        };
        if !abandon_pending_launches && !existing.pending_launches.is_empty() {
            let count = existing.pending_launches.len();
            let launches = if count == 1 {
                "launch belongs"
            } else {
                "launches belong"
            };
            return Err(format!(
                "Can't re-pair {}: {count} pending {launches} to the previous store identity.",
                existing.display_name
            ));
        }
        let new_identity = HostIdentity {
            store_id: new_store_id.clone(),
            channel: existing.channel.clone(),
        };
        if let Some((other_id, other_entry)) = self.find_by_identity(&new_identity)
            && other_id != id
        {
            return Err(format!(
                "that server identity is already registered as {}",
                other_entry.display_name()
            ));
        }
        let mut updated = existing;
        if updated.store_id != new_store_id {
            updated.failed_launches.clear();
        }
        updated.store_id = new_store_id;
        if abandon_pending_launches {
            updated.pending_launches.clear();
        }
        if new_remote_bin.is_some() {
            updated.remote_bin = new_remote_bin;
        }
        updated.last_activity_seq = 0;
        updated.last_synced_ms = None;
        updated.known_causes = None;
        updated.explicitly_disconnected = false;
        let connector = SshConnector::new(updated.ssh_config())?;
        let ssh = connector.handle();
        let candidate = self.candidate_records(
            |_| true,
            |rid, rec| {
                if rid == id {
                    *rec = updated.clone();
                }
            },
        );
        self.persist_records(&candidate)?;
        let old = self.remotes.remove(id).expect("checked contains_key");
        old.handle.revoke();
        // Another store may be another machine.
        old.end_forwards();
        old.hub().update(cx, |h, cx| {
            h.set_explicitly_disconnected(true, cx);
            h.pause();
        });
        let host_id = HostId::Remote(id.clone());
        #[cfg(any(test, feature = "test-support"))]
        let hub = if self.offline {
            SyncHub::new_offline(host_id.clone(), updated.channel.clone(), cx)
        } else {
            SyncHub::start_with_connector(
                host_id.clone(),
                updated.channel.clone(),
                connector,
                false,
                cx,
            )
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let hub = SyncHub::start_with_connector(
            host_id.clone(),
            updated.channel.clone(),
            connector,
            false,
            cx,
        );
        let actions = Actions::start(host_id.clone(), hub.clone(), cx);
        let entry = build_entry(
            host_id.clone(),
            updated.channel.clone(),
            hub,
            actions,
            Some(updated),
            Some(ssh),
            None,
            cx,
        );
        self.remotes.insert(id.clone(), entry);
        self.asked_lost(&HostId::Remote(id.clone()), cx);
        self.rebuild_aliases();
        cx.emit(HostChange::Replaced(host_id));
        cx.notify();
        Ok(())
    }

    /// Explicitly disconnects a remote server and persists the choice so it
    /// stays offline across sleep, network changes, and restarts.
    pub fn disconnect_remote(
        &mut self,
        id: &ServerId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.update_record(id, |rec| {
            rec.explicitly_disconnected = true;
            Ok(true)
        })?;
        let hub = self
            .remotes
            .get(id)
            .expect("checked by update_record")
            .hub()
            .clone();
        hub.update(cx, |h, cx| {
            h.set_explicitly_disconnected(true, cx);
            h.pause();
        });
        if let Some(forwards) = self.remotes.get(id).and_then(HostEntry::forwards) {
            forwards.suspend();
        }
        cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
        cx.notify();
        Ok(())
    }

    /// Clears an explicit disconnect on a remote server and resumes connecting,
    /// or interrupts reconnect backoff immediately when the host dropped
    /// unexpectedly.
    pub fn reconnect_remote(
        &mut self,
        id: &ServerId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let was_explicit = self.update_record(id, |rec| {
            if !rec.explicitly_disconnected {
                return Ok(false);
            }
            rec.explicitly_disconnected = false;
            Ok(true)
        })?;
        let hub = self
            .remotes
            .get(id)
            .expect("checked by update_record")
            .hub()
            .clone();
        hub.update(cx, |h, cx| {
            h.set_explicitly_disconnected(false, cx);
            if was_explicit {
                h.resume();
            } else {
                h.retry(cx);
            }
        });
        // Ports open again once the server is known to be the right one.
        if hub.read(cx).state().identity_mismatch().is_none()
            && let Some(forwards) = self.remotes.get(id).and_then(HostEntry::forwards)
        {
            forwards.resume();
        }
        cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
        cx.notify();
        Ok(())
    }

    /// Persists a pending remote launch ID before sending the launch request.
    pub fn record_pending_launch(
        &mut self,
        id: &ServerId,
        launch: PendingLaunch,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.update_record(id, |rec| {
            if rec
                .pending_launches
                .iter()
                .any(|l| l.request_id == launch.request_id)
            {
                return Err(format!(
                    "pending launch {} already recorded",
                    launch.request_id.0
                ));
            }
            rec.pending_launches.push(launch);
            Ok(true)
        })?;
        cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
        cx.notify();
        Ok(())
    }

    /// Removes a resolved pending remote launch ID and persists the update.
    pub fn resolve_pending_launch(
        &mut self,
        id: &ServerId,
        request_id: LaunchRequestId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.update_record(id, |rec| {
            let before = rec.pending_launches.len();
            rec.pending_launches.retain(|l| l.request_id != request_id);
            Ok(rec.pending_launches.len() != before)
        })? {
            cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
            cx.notify();
        }
        Ok(())
    }

    /// Keeps a pending launch that ended without an agent, `reason` saying
    /// why unless the user canceled it, in place of its draft's last one.
    pub fn fail_pending_launch(
        &mut self,
        id: &ServerId,
        request_id: LaunchRequestId,
        reason: Option<String>,
        left: Option<chasm_protocol::LeftWorktree>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.update_record(id, |rec| {
            let pending = &mut rec.pending_launches;
            let Some(at) = pending.iter().position(|l| l.request_id == request_id) else {
                return Ok(false);
            };
            let launch = pending.remove(at);
            if launch.origin_session.is_some() {
                rec.failed_launches.retain(|f| {
                    f.launch.origin_session != launch.origin_session
                        || f.launch.origin_host != launch.origin_host
                });
                rec.failed_launches.push(FailedLaunch {
                    launch,
                    reason,
                    left,
                });
            }
            Ok(true)
        })? {
            cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
            cx.notify();
        }
        Ok(())
    }

    /// Drops a failed launch that is no longer to be tried again.
    pub fn forget_failed_launch(
        &mut self,
        id: &ServerId,
        request_id: LaunchRequestId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.update_record(id, |rec| {
            let before = rec.failed_launches.len();
            (rec.failed_launches).retain(|f| f.launch.request_id != request_id);
            Ok(rec.failed_launches.len() != before)
        })? {
            cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
            cx.notify();
        }
        Ok(())
    }

    /// Marks a persisted pending launch as having a pending user cancellation
    /// so reconnects dispatch `CancelLaunch` even across app restarts.
    pub fn mark_pending_launch_cancel(
        &mut self,
        id: &ServerId,
        request_id: LaunchRequestId,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.update_record(id, |rec| {
            let Some(existing) = rec
                .pending_launches
                .iter_mut()
                .find(|l| l.request_id == request_id)
            else {
                return Ok(false);
            };
            if existing.cancel_requested {
                return Ok(false);
            }
            existing.cancel_requested = true;
            Ok(true)
        })? {
            cx.emit(HostChange::Updated(HostId::Remote(id.clone())));
            cx.notify();
        }
        Ok(())
    }

    /// Returns a verified [`SshConfig`] for opening a separate remote terminal
    /// stream to `id`. Returns `None` when revoked, explicitly disconnected,
    /// identity-mismatched, or missing a pinned `store_id`.
    pub fn remote_terminal_config(&self, id: &ServerId, cx: &App) -> Option<SshConfig> {
        let entry = self.remotes.get(id)?;
        if entry.handle.is_revoked() {
            return None;
        }
        let record = entry.record.as_ref()?;
        if record.explicitly_disconnected {
            return None;
        }
        let hub = entry.handle.hub.read(cx);
        if hub.state().explicitly_disconnected() || hub.state().identity_mismatch().is_some() {
            return None;
        }
        if record.store_id.is_empty() || record.channel.is_empty() {
            return None;
        }
        Some(record.ssh_config())
    }

    /// Puts `forwards` in place of what opens the server's ports.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_forwards(&mut self, id: &ServerId, forwards: Arc<dyn Forwards>) {
        self.remotes.get_mut(id).expect("a server").forwards = Some(forwards);
    }

    /// Sends bridge-level wake probes on all connected remote SSH handles.
    pub fn probe_wake_all(&self) {
        for entry in self.remotes.values() {
            if entry
                .record
                .as_ref()
                .is_some_and(|r| r.explicitly_disconnected)
            {
                continue;
            }
            if let Some(ssh) = &entry.ssh {
                ssh.probe_wake();
            }
            if let Some(forwards) = &entry.forwards {
                forwards.probe();
            }
        }
    }

    /// Transactionally edits one remote server's persisted record: clones once,
    /// applies `edit`, persists the resulting candidate set if `edit` returns
    /// `Ok(true)`, and commits that exact persisted record into `self.remotes`.
    /// Leaves live state untouched if persistence fails or `edit` returns
    /// `Ok(false)` / `Err(_)`.
    fn update_record(
        &mut self,
        id: &ServerId,
        edit: impl FnOnce(&mut ServerRecord) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let Some(entry) = self.remotes.get(id) else {
            return Err(format!("unknown server {id}"));
        };
        let Some(mut updated) = entry.record.clone() else {
            return Err(format!("missing registration record for {id}"));
        };
        if !edit(&mut updated)? {
            return Ok(false);
        }
        let candidate: Vec<ServerRecord> = self
            .remotes
            .iter()
            .filter_map(|(rid, e)| {
                if rid == id {
                    Some(updated.clone())
                } else {
                    e.record.clone()
                }
            })
            .collect();
        self.persist_records(&candidate)?;
        if let Some(entry) = self.remotes.get_mut(id) {
            entry.record = Some(updated);
        }
        Ok(true)
    }

    fn candidate_records(
        &self,
        keep: impl Fn(&ServerRecord) -> bool,
        mut edit: impl FnMut(&ServerId, &mut ServerRecord),
    ) -> Vec<ServerRecord> {
        self.remotes
            .iter()
            .filter_map(|(id, entry)| {
                let mut rec = entry.record.clone()?;
                if !keep(&rec) {
                    return None;
                }
                edit(id, &mut rec);
                Some(rec)
            })
            .collect()
    }

    fn persist_records(&self, records: &[ServerRecord]) -> Result<(), String> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        store.save(records)
    }

    fn persist(&self) -> Result<(), String> {
        let records: Vec<ServerRecord> = self
            .remotes
            .values()
            .filter_map(|e| e.record.clone())
            .collect();
        self.persist_records(&records)
    }

    fn rebuild_aliases(&mut self) {
        self.aliases = AliasRegistry::new();
        for entry in self.remotes.values() {
            if let Some(record) = &entry.record
                && let Some(identity) = record.identity()
            {
                let _ = self.aliases.register(record.destination.clone(), identity);
            }
        }
    }

    fn hub_observed(&mut self, host: &HostId, cx: &mut Context<Self>) {
        let Some(entry) = (match host {
            HostId::Local => Some(&mut self.local),
            HostId::Remote(id) => self.remotes.get_mut(id),
        }) else {
            return;
        };
        let explicit = entry
            .record
            .as_ref()
            .is_some_and(|r| r.explicitly_disconnected);
        let (status, connection, error, connected) = {
            let hub = entry.hub().read(cx);
            let state = hub.state();
            let error = state.error().map(str::to_owned);
            (
                HostStatus::from_hub(hub),
                state.connection(),
                error,
                state.connected(),
            )
        };
        let error_changed = error != entry.last_error;
        entry.last_error = error;
        let reconnected =
            !explicit && connection != entry.last_connection && connection > 0 && status.is_ready();
        let status_changed = status != entry.last_status;
        let previous = std::mem::replace(&mut entry.last_status, status.clone());
        if previous.is_ready() && !status.is_ready() {
            entry.went_ms = Some(crate::times::now_ms());
        }
        if status_changed && let Some(forwards) = &entry.forwards {
            let mismatch = |status: &HostStatus| matches!(status, HostStatus::IdentityMismatch(_));
            if mismatch(&status) {
                forwards.suspend();
            } else if mismatch(&previous) && !explicit {
                forwards.resume();
            }
        }
        if reconnected {
            entry.last_connection = connection;
            // The server is back: its ports needn't wait their turn.
            if let Some(forwards) = &entry.forwards {
                forwards.retry();
            }
            if let Some(record) = &mut entry.record {
                record.last_synced_ms = Some(chasm_core::clock::now_ms());
                let _ = self.persist();
            }
            cx.emit(HostChange::Reconnected {
                host: host.clone(),
                connection,
            });
            cx.notify();
        } else if status_changed || error_changed {
            cx.emit(HostChange::Updated(host.clone()));
            cx.notify();
        }
        // A connection replaced at once leaves the status as it was.
        if (status_changed || reconnected)
            && let HostId::Remote(id) = host
        {
            self.remote_status_changed(id, &previous, &status, cx);
        }
        if !connected {
            self.asked_lost(host, cx);
        }
    }
}

/// The servers whose ports are forwarded to this machine.
#[derive(Default)]
struct Forwarding(chasm_client::tunnel::Servers);

impl Global for Forwarding {}

#[allow(clippy::too_many_arguments)]
fn build_entry(
    host_id: HostId,
    channel: String,
    hub: Entity<SyncHub>,
    actions: Entity<Actions>,
    record: Option<ServerRecord>,
    ssh: Option<SshHandle>,
    config_error: Option<String>,
    cx: &mut Context<HostRegistry>,
) -> HostEntry {
    let last_status = HostStatus::from_hub(hub.read(cx));
    let last_connection = hub.read(cx).state().connection();
    let forwards = record.as_ref().map(|record| {
        let servers = &cx.default_global::<Forwarding>().0;
        let forwards = PortForwarder::among(record.ssh_config(), servers);
        if record.explicitly_disconnected {
            forwards.suspend();
        }
        Arc::new(forwards) as Arc<dyn Forwards>
    });
    let observe_id = host_id.clone();
    let sub = cx.observe(&hub, move |this, _, cx| {
        this.hub_observed(&observe_id, cx);
    });
    let from = host_id.clone();
    let called = cx.subscribe(&hub, move |this, _, call: &MachineCall, cx| {
        this.relay(&from, call, cx);
    });
    let index = (!cx.is_test()).then(|| hub.update(cx, |hub, cx| hub.acquire(Topic::Index {}, cx)));
    HostEntry {
        handle: HostHandle {
            id: host_id,
            hub,
            actions,
            revoked: Arc::new(AtomicBool::new(false)),
        },
        channel,
        record,
        ssh,
        config_error,
        last_connection,
        last_status,
        last_error: None,
        causes_unsaved: false,
        went_ms: None,
        remote_update: RemoteUpdate::default(),
        uninstall: Uninstall::default(),
        forwards,
        _index: index,
        _subs: vec![sub, called],
    }
}

#[cfg(test)]
mod tests;
