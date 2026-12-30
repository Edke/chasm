//! Connections: the handshake, and one thread each for reading requests,
//! answering slow ones and writing.

use std::io::BufReader;
use std::net::Shutdown;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

use chasm_core::ipc::{IpcListener, IpcStream};
use chasm_device_protocol::run::{Intent, JOURNAL_DIR};
use chasm_device_protocol::{
    Act, Action, Actor, Event, Expectation, Features, Gated, Hello, InputEvent, MAX_DETAIL,
    MAX_REQUEST, MAX_TEXT, PROTOCOL, Refusal, Request, RequestId, Role, Selector, Target,
    TypedText, Welcome, speaks, write_gated,
};
use chasm_shim_protocol::framing;

use crate::shim::{Copying, Refused, Shim};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one write may wait for a client that doesn't read.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Reads of the interface and screen a connection may have waiting.
const MAX_READS: usize = 8;
/// The longest session, turn or other ID a client may name.
const MAX_ID: usize = 256;

/// What the connections serve.
pub(crate) struct Server {
    pub shim: Arc<Shim>,
    pub intent: Intent,
    pub instance: u32,
    pub dir: PathBuf,
}

/// Accepts connections forever, serving each on its own threads.
pub(crate) fn accept(server: Arc<Server>, listener: &IpcListener) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let server = server.clone();
                thread::spawn(move || server.serve(stream));
            }
            Err(e) => {
                // Such as too many open files, which take a while to go.
                log!("accept failed: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// A connection past its handshake.
struct Connection {
    id: u64,
    role: Role,
    features: Features,
}

enum Read {
    Tree { req: u64, offscreen: bool },
    Screenshot { req: u64 },
    Copied { req: u64, copying: Copying },
}

impl Server {
    fn serve(self: Arc<Self>, stream: IpcStream) {
        let (Ok(mut write_half), Ok(control)) = (stream.try_clone(), stream.try_clone()) else {
            return;
        };
        let _ = write_half.set_write_timeout(Some(WRITE_TIMEOUT));
        let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
        let mut reader = BufReader::new(stream);
        let first = read_request(&mut reader);
        let _ = reader.get_ref().set_read_timeout(None);
        let connection = match self.greet(first, control) {
            Ok(connection) => connection,
            Err(refused) => {
                let _ = write_gated(&mut write_half, Features::EMPTY, &refused.event(None));
                let _ = write_half.shutdown(Shutdown::Both);
                return;
            }
        };
        let id = connection.id;
        thread::spawn({
            let server = self.clone();
            move || {
                let journal = server.dir.join(JOURNAL_DIR);
                server.shim.clients.serve(id, write_half, &journal);
                server.shim.clients.remove(id);
            }
        });
        let (reads, waiting) = mpsc::sync_channel(MAX_READS);
        thread::spawn({
            let server = self.clone();
            move || server.answer(id, &waiting)
        });
        self.read(&connection, &mut reader, &reads);
        self.shim.clients.remove(id);
        self.shim.disconnected(id);
    }

    /// Checks the first message. One meant for another run is refused before
    /// it could fence this run's daemon.
    fn greet(
        &self,
        first: Result<Option<Request>, ReadError>,
        socket: IpcStream,
    ) -> Result<Connection, Refused> {
        let Ok(Some(Request::Hello(Hello {
            protocol,
            channel,
            role,
            epoch,
            device_id,
            run_id,
            features,
        }))) = first
        else {
            return Err(Refused::new(Refusal::BadRequest, "expected Hello"));
        };
        let intent = &self.intent;
        if !speaks(protocol) {
            let detail = format!("shim speaks protocol {PROTOCOL}");
            return Err(Refused::new(Refusal::UnsupportedProtocol, detail));
        }
        if channel != intent.channel {
            let detail = format!("shim channel is {}", intent.channel);
            return Err(Refused::new(Refusal::WrongChannel, detail));
        }
        if device_id != intent.device_id || run_id != intent.run_id {
            let detail = format!("shim serves {} run {}", intent.device_id, intent.run_id);
            return Err(Refused::new(Refusal::WrongRun, detail));
        }
        let features = features.intersection(Features::ALL);
        let (id, fenced) = self.shim.admit(role == Role::Daemon, epoch)?;
        if let Some(fenced) = fenced {
            let event = Refused::new(Refusal::Fenced, format!("epoch {epoch} took over"));
            self.shim.clients.close(fenced, &event.event(None));
        }
        self.shim.clients.add(id, socket, features, |state| {
            Event::Welcome(Box::new(Welcome {
                protocol: PROTOCOL,
                build_id: chasm_build::BUILD_ID.to_owned(),
                device_id,
                run_id,
                instance: self.instance,
                features,
                next_seq: self.shim.journal.next_seq(),
                state,
            }))
        });
        Ok(Connection { id, role, features })
    }

    fn read(
        &self,
        connection: &Connection,
        reader: &mut BufReader<IpcStream>,
        reads: &SyncSender<Read>,
    ) {
        loop {
            let refused = match read_request(reader) {
                Ok(Some(request)) => {
                    let id = request_id(&request);
                    match self.handle(connection, request, reads) {
                        Ok(()) => continue,
                        Err(refused) => refused.event(id),
                    }
                }
                Err(ReadError::Bad(detail)) => {
                    Refused::new(Refusal::BadRequest, detail).event(None)
                }
                Ok(None) | Err(ReadError::Closed) => return,
            };
            self.shim.clients.send(connection.id, &refused);
        }
    }

    fn handle(
        &self,
        connection: &Connection,
        request: Request,
        reads: &SyncSender<Read>,
    ) -> Result<(), Refused> {
        if !connection.features.contains(request.required_features()) {
            return Err(Refused::new(Refusal::Unsupported, "not negotiated"));
        }
        let id = connection.id;
        let daemon = connection.role == Role::Daemon;
        let only = |allowed: bool, who: &str| {
            let refused = || Refused::new(Refusal::NotAllowed, format!("only {who} may"));
            allowed.then_some(()).ok_or_else(refused)
        };
        match request {
            Request::Hello(_) => Err(Refused::new(Refusal::BadRequest, "already said Hello")),
            Request::Show { visible } => {
                only(!daemon, "a viewer")?;
                self.shim.clients.show(id, visible);
                self.shim.watch();
                Ok(())
            }
            Request::Input { actor, event } => {
                only(
                    daemon || actor == Actor::User,
                    "chasmd speaks for agents, it",
                )?;
                check_actor(&actor)?;
                check_event(&event)?;
                self.shim.input(id, daemon, actor, event)
            }
            Request::Act(act) => {
                only(daemon, "chasmd")?;
                check_act(&act)?;
                self.shim.act(id, *act)
            }
            Request::Step(step) => {
                only(daemon, "chasmd")?;
                check_actor(&step.actor)?;
                self.shim.step(id, *step)
            }
            Request::CancelAct { id: act } => {
                only(daemon, "chasmd")?;
                self.shim.cancel(id, act)
            }
            Request::Release { actor } => {
                only(
                    daemon || actor == Actor::User,
                    "chasmd speaks for agents, it",
                )?;
                self.shim.release(id, daemon, &actor)
            }
            Request::Tree { req, offscreen } => {
                self.shim.check_readable(daemon)?;
                queue(reads, Read::Tree { req, offscreen })
            }
            Request::Screenshot { req } => queue(reads, Read::Screenshot { req }),
            Request::Copy { req } => {
                only(!daemon, "a viewer")?;
                let copying = self.shim.copying()?;
                queue(reads, Read::Copied { req, copying })
            }
            Request::Tail { from, kinds } => {
                self.shim.clients.follow(id, from, kinds);
                Ok(())
            }
            Request::Pause { paused } => {
                only(!daemon, "a viewer")?;
                self.shim.pause(id, paused)
            }
            Request::Lock { locked } => {
                only(daemon, "chasmd")?;
                self.shim.lock(id, locked)
            }
            Request::Shutdown {} => {
                only(daemon, "chasmd")?;
                self.shim.end_by(id)
            }
        }
    }

    /// Answers a connection's reads in order. They take a while, and a
    /// user's input on the same connection doesn't wait for them.
    fn answer(&self, id: u64, reads: &Receiver<Read>) {
        for read in reads {
            if !self.shim.clients.wait_room(id) {
                return;
            }
            let (req, answer) = match read {
                Read::Tree { req, offscreen } => (
                    req,
                    self.shim.tree(offscreen).map(|tree| Event::Tree {
                        req,
                        tree: Box::new(tree),
                    }),
                ),
                Read::Screenshot { req } => (
                    req,
                    self.shim
                        .screenshot()
                        .map(|file| Event::Screenshot { req, file }),
                ),
                Read::Copied { req, copying } => (
                    req,
                    self.shim.copied(copying).map(|text| Event::Copied {
                        req,
                        text: TypedText(text),
                    }),
                ),
            };
            let event = answer.unwrap_or_else(|refused| refused.event(Some(RequestId::Req(req))));
            self.shim.clients.send(id, &event);
        }
    }
}

fn queue(reads: &SyncSender<Read>, read: Read) -> Result<(), Refused> {
    reads.try_send(read).map_err(|e| match e {
        TrySendError::Full(_) => Refused::new(Refusal::Busy, "too many reads are waiting"),
        TrySendError::Disconnected(_) => Refused::new(Refusal::Unavailable, "closing"),
    })
}

fn request_id(request: &Request) -> Option<RequestId> {
    match request {
        Request::Act(act) => Some(RequestId::Act(act.id)),
        Request::CancelAct { id } => Some(RequestId::Act(*id)),
        Request::Tree { req, .. } | Request::Screenshot { req } | Request::Copy { req } => {
            Some(RequestId::Req(*req))
        }
        _ => None,
    }
}

enum ReadError {
    /// Not a request, but the next one can be read.
    Bad(String),
    Closed,
}

fn read_request(reader: &mut BufReader<IpcStream>) -> Result<Option<Request>, ReadError> {
    let Some(payload) = framing::read_frame(reader).map_err(|_| ReadError::Closed)? else {
        return Ok(None);
    };
    if payload.len() > MAX_REQUEST {
        let detail = format!("a request of {} bytes is too large", payload.len());
        return Err(ReadError::Bad(detail));
    }
    // The decoder's message may quote the request, and a request may hold
    // a secret; this goes back to its sender only.
    framing::decode_msg(&payload)
        .map(Some)
        .map_err(|e| ReadError::Bad(e.to_string()))
}

fn bad(detail: &str) -> Refused {
    Refused::new(Refusal::BadRequest, detail)
}

fn check_actor(actor: &Actor) -> Result<(), Refused> {
    match actor {
        Actor::User => Ok(()),
        Actor::Agent { session, turn } => {
            let turn = turn.as_deref().unwrap_or_default();
            if session.is_empty() || session.len() > MAX_ID || turn.len() > MAX_ID {
                return Err(bad("an agent needs a session's ID"));
            }
            Ok(())
        }
    }
}

fn check_event(event: &InputEvent) -> Result<(), Refused> {
    match event {
        InputEvent::Touch { at, .. } if !at.is_finite() => Err(bad("the place isn't a number")),
        InputEvent::Text { text } if text.0.len() > MAX_TEXT => Err(bad("the text is too long")),
        _ => Ok(()),
    }
}

fn check_act(act: &Act) -> Result<(), Refused> {
    check_actor(&act.actor)?;
    match &act.action {
        Action::Tap { target, .. } => check_target(target)?,
        Action::Drag { from, to, .. } => {
            check_target(from)?;
            check_target(to)?;
        }
        Action::Type { target, text, .. } => {
            if text.0.len() > MAX_TEXT {
                return Err(bad("the text is too long"));
            }
            target.as_ref().map_or(Ok(()), check_target)?;
        }
        Action::Key { .. }
        | Action::Button { .. }
        | Action::Rotate { .. }
        | Action::Fold { .. }
        | Action::Wait { .. } => {}
    }
    match &act.expect {
        None => Ok(()),
        Some(Expectation::Appears(s) | Expectation::Disappears(s)) => check_selector(s),
        Some(Expectation::Value { of, .. }) => check_selector(of),
    }
}

fn check_target(target: &Target) -> Result<(), Refused> {
    match target {
        Target::Element(_) => Ok(()),
        Target::Match(selector) => check_selector(selector),
        Target::Point(at) if at.is_finite() => Ok(()),
        Target::Point(_) => Err(bad("the place isn't a number")),
    }
}

fn check_selector(selector: &Selector) -> Result<(), Refused> {
    let texts = [
        &selector.identifier,
        &selector.label,
        &selector.class,
        &selector.text,
    ];
    if texts.iter().all(|t| t.is_none()) {
        return Err(bad("a selector needs a property"));
    }
    if texts.into_iter().flatten().any(|t| t.len() > MAX_DETAIL) {
        return Err(bad("a selector's text is too long"));
    }
    Ok(())
}
