// Copyright (c) 2026 Ricardo Olsen / DSC Systems. All rights reserved.
// Source-available under the DSC Systems Source-Available License; see LICENSE.

//! The IEC 60870-5-103 secondary station: a protection device.
//!
//! It speaks only when polled. Data handed to [`Device`] is buffered, events as
//! class 1 and cyclic measurands as class 2, until the master asks for it. The
//! server answers both link resets with its identification, and runs general
//! interrogation, time synchronization and general commands through a
//! [`ServerHandler`]. Generic services and disturbance data are not answered.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{Notify, mpsc, watch};

use crate::asdu::{TimeZone, VariableStruct};
use crate::cs101::{ControlField, Frame, LinkStream, Transporter, prim_fc, sec_fc};
use crate::cs101::{SerialConfig, TcpConfig, TransportType};
use crate::cs101::{receive_frames, write_frames};
use crate::cs103::asdu::{
    Asdu, Cause, GLOBAL_COMMON_ADDR, GeneralCommandInfo, IdentificationInfo, MeasurandsInfo,
    TimeTaggedInfo, TimeTaggedMeasurandsInfo, TypeId,
};
use crate::cs103::client::PRIM_FC_RESET_FCB;
use crate::cs103::config::{Config, DEFAULT_MAX_SEND_QUEUE_SIZE, LINK_ADDR_SIZE};
use crate::cs103::elements::{Dco, Dpi, fun, inf};
use crate::error::{Error, Result};
use crate::secevent::{Action, Event, Kind, PeerInfo, Security, Session, endpoint_security};

/// How long a [`Server`] waits before it opens a failed TCP transport again.
pub const DEFAULT_SERVER_RECONNECT_INTERVAL: Duration = Duration::from_secs(5);

/// How many requests may wait for the handlers. When it is full the device
/// answers NACK and the master repeats the request.
const HANDLER_QUEUE_SIZE: usize = 50;

/// Configuration of a [`Server`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// How the FT1.2 frames are carried.
    pub transport: TransportType,
    /// Serial port settings, used with [`TransportType::Serial`].
    pub serial: SerialConfig,
    /// TCP settings, used by the other transports.
    pub tcp: TcpConfig,
    /// Address of this device, 0 to 254; also the common address of its ASDUs.
    pub link_address: u8,
    /// What the device reports after a reset. `fun` should be the main function
    /// type of the device, `col` defaults to 2 (no generic services) and `inf`
    /// is set by the server.
    pub identification: IdentificationInfo,
    /// Cap on the events, and separately the measurands, waiting to be polled.
    pub max_queue_size: usize,
    /// Wait before a failed TCP transport is opened again. A serial port is
    /// opened once.
    pub reconnect_interval: Duration,
    /// Time zone the CP32/CP56 time tags of this link are expressed in.
    pub time_zone: TimeZone,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            transport: TransportType::Serial,
            serial: SerialConfig::default(),
            tcp: TcpConfig::default(),
            link_address: 1,
            identification: IdentificationInfo {
                fun: fun::GLOBAL,
                col: 2,
                ascii: "RSIEC5".into(),
                ..Default::default()
            },
            max_queue_size: DEFAULT_MAX_SEND_QUEUE_SIZE,
            reconnect_interval: DEFAULT_SERVER_RECONNECT_INTERVAL,
            time_zone: TimeZone::Utc,
        }
    }
}

impl ServerConfig {
    /// Substitute the default for each unset value, then check the rest.
    pub fn valid(&mut self) -> Result<()> {
        // The transport rules are those of the master.
        let mut transport = Config {
            transport: self.transport,
            serial: self.serial.clone(),
            tcp: self.tcp.clone(),
            ..Default::default()
        };
        transport.valid()?;
        self.tcp = transport.tcp;
        if self.link_address == GLOBAL_COMMON_ADDR {
            return Err(Error::Config("link address 255 is the broadcast address"));
        }
        if self.identification.fun == 0 {
            self.identification.fun = fun::GLOBAL;
        }
        if self.identification.col == 0 {
            self.identification.col = 2;
        }
        Asdu::identification(self.link_address, Cause::RESET_CU, &self.identification)?;
        if self.max_queue_size == 0 {
            self.max_queue_size = DEFAULT_MAX_SEND_QUEUE_SIZE;
        }
        if self.reconnect_interval.is_zero() {
            self.reconnect_interval = DEFAULT_SERVER_RECONNECT_INTERVAL;
        }
        Ok(())
    }

    fn link_config(&self) -> crate::cs101::Config {
        crate::cs101::Config {
            transport: self.transport,
            serial: self.serial.clone(),
            tcp: self.tcp.clone(),
            link_address: self.link_address as u16,
            link_addr_size: LINK_ADDR_SIZE,
            ..Default::default()
        }
    }
}

/// A protection device's way to report data, implemented by [`Server`].
///
/// Everything is buffered until the master polls for it: as class 2 when the
/// cause is [`Cause::CYCLIC`], as class 1 otherwise. A class 2 ASDU replaces
/// one of the same type, FUN and INF that is still waiting, so the master
/// always gets the latest values.
///
/// Masters start with a reset of the communication unit, which empties the
/// buffers: what was not polled before it is lost, and the master learns the
/// current state from its general interrogation.
pub trait Device: Send + Sync {
    /// The address of this device.
    fn common_addr(&self) -> u8;

    /// The time zone of this link's time tags.
    fn time_zone(&self) -> TimeZone;

    /// Buffer an ASDU until the master polls for it.
    fn send(&self, a: Asdu) -> Result<()>;

    /// Send the identification message, ASDU 5. The server does so by itself
    /// after a reset; a device that has just started may send it with
    /// [`Cause::START_RESTART`] or [`Cause::POWER_ON`].
    fn send_identification(&self, cause: Cause) -> Result<()>;

    /// Send a state change as ASDU 1. The cause is usually
    /// [`Cause::SPONTANEOUS`], or [`Cause::REMOTE_OPERATION`] or
    /// [`Cause::LOCAL_OPERATION`] for a change caused by a command.
    fn send_event(&self, cause: Cause, info: &TimeTaggedInfo) -> Result<()> {
        self.send(Asdu::time_tagged(
            self.common_addr(),
            cause,
            info,
            self.time_zone(),
        ))
    }

    /// Send an event of a fault as ASDU 2, which adds the fault number and the
    /// time since the fault started.
    fn send_fault_event(&self, info: &TimeTaggedInfo) -> Result<()> {
        self.send(Asdu::time_tagged_rel(
            self.common_addr(),
            Cause::SPONTANEOUS,
            info,
            self.time_zone(),
        ))
    }

    /// Send cyclic measurands as ASDU 3 or 9.
    fn send_measurands(&self, type_id: TypeId, info: &MeasurandsInfo) -> Result<()> {
        self.send(Asdu::measurands(
            type_id,
            self.common_addr(),
            Cause::CYCLIC,
            info,
        )?)
    }

    /// Send a fault location as ASDU 4.
    fn send_fault_location(&self, info: &TimeTaggedMeasurandsInfo) -> Result<()> {
        self.send(Asdu::time_tagged_measurands(
            self.common_addr(),
            Cause::SPONTANEOUS,
            info,
            self.time_zone(),
        ))
    }
}

/// The application of a protection device.
///
/// Handlers run one at a time, apart from the link layer: the device keeps
/// answering polls while one runs.
#[async_trait::async_trait]
pub trait ServerHandler: Send + Sync + 'static {
    /// The state of the device for a general interrogation (ASDU 7). The
    /// server sends each entry with [`Cause::GI`] and then the termination.
    /// After an error nothing is sent.
    async fn interrogation(&self, device: &dyn Device, scn: u8) -> Result<Vec<TimeTaggedInfo>> {
        let (_, _) = (device, scn);
        Ok(Vec::new())
    }

    /// Run a general command (ASDU 20). The server acknowledges it: positively
    /// for `Ok`, negatively for an error. The new state is reported apart, with
    /// [`Device::send_event`] and [`Cause::REMOTE_OPERATION`].
    async fn command(&self, device: &dyn Device, cmd: GeneralCommandInfo) -> Result<()> {
        let (_, _) = (device, cmd);
        Err(Error::CommandRefused)
    }

    /// Set the clock of the device (ASDU 6). The server confirms unless this
    /// returns an error or the master sent a broadcast.
    async fn time_sync(&self, device: &dyn Device, time: DateTime<Utc>) -> Result<()> {
        let (_, _) = (device, time);
        Ok(())
    }

    /// Every other type, which the server does not answer.
    async fn asdu(&self, device: &dyn Device, pack: &Asdu) -> Result<()> {
        let (_, _) = (device, pack);
        Ok(())
    }

    /// Every ASDU, before it is dispatched.
    async fn asdu_all(&self, device: &dyn Device, pack: &Asdu) -> Result<()> {
        let (_, _) = (device, pack);
        Ok(())
    }
}

/// An encoded ASDU waiting to be polled.
struct Queued {
    raw: Vec<u8>,
    type_id: TypeId,
    fun: u8,
    inf: u8,
}

impl Queued {
    fn new(a: &Asdu) -> Result<Queued> {
        Ok(Queued {
            raw: a.marshal_binary()?,
            type_id: a.type_id,
            fun: a.fun(),
            inf: a.inf(),
        })
    }
}

/// The output buffers. Interrogation replies wait apart from events, so that
/// events overtake them and a new interrogation can discard them.
#[derive(Default)]
struct Queues {
    class1: VecDeque<Queued>,
    gi: VecDeque<Queued>,
    class2: VecDeque<Queued>,
    gi_generation: u64,
}

impl Queues {
    fn class1_pending(&self) -> bool {
        !self.class1.is_empty() || !self.gi.is_empty()
    }

    /// Drop the interrogation in progress and return the number of the next.
    fn supersede_gi(&mut self) -> u64 {
        self.gi.clear();
        self.gi_generation += 1;
        self.gi_generation
    }
}

/// A request from the master waiting for a handler.
struct Request {
    asdu: Asdu,
    /// Broadcast: every device got it, none may answer.
    no_reply: bool,
    /// The interrogation this request started.
    gi_generation: u64,
}

/// The link state of one connection.
struct LinkState {
    fcb_expected: bool,
    /// Answer to the last frame with FCV=1, for repetitions.
    last_response: Option<Vec<u8>>,
}

impl Default for LinkState {
    fn default() -> Self {
        LinkState {
            fcb_expected: true,
            last_response: None,
        }
    }
}

/// An IEC 60870-5-103 secondary station.
pub struct Server<H: ServerHandler> {
    security: Arc<Security>,
    security_session: Mutex<Option<Session>>,
    config: ServerConfig,
    handler: Arc<H>,
    queues: Mutex<Queues>,
    connected: AtomicBool,
    link_active: AtomicBool,
    active_notify: Notify,
    shutdown: watch::Sender<bool>,
    started: AtomicBool,
    server_number: usize,
    transporter: Mutex<Option<Arc<Transporter>>>,
}

impl<H: ServerHandler> Server<H> {
    endpoint_security!();

    /// Build a device. It fails when `config` is not valid.
    pub fn new(handler: H, mut config: ServerConfig) -> Result<Arc<Self>> {
        config.valid()?;
        Ok(Arc::new(Server {
            security: Arc::new(Security::default()),
            security_session: Mutex::new(None),
            config,
            handler: Arc::new(handler),
            queues: Mutex::new(Queues::default()),
            connected: AtomicBool::new(false),
            link_active: AtomicBool::new(false),
            active_notify: Notify::new(),
            shutdown: watch::channel(false).0,
            started: AtomicBool::new(false),
            server_number: 0,
            transporter: Mutex::new(None),
        }))
    }

    /// Set the server index reported in security events.
    pub fn with_server_number(mut self: Arc<Self>, n: usize) -> Arc<Self> {
        let s = Arc::get_mut(&mut self).expect("configure before starting");
        s.server_number = n;
        self
    }

    /// Whether the transport is open.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Whether the master has reset the link on the current connection.
    pub fn is_link_active(&self) -> bool {
        self.link_active.load(Ordering::Acquire)
    }

    /// Wait until the master has reset the link.
    pub async fn wait_link_active(&self) {
        loop {
            let notified = self.active_notify.notified();
            if self.is_link_active() {
                return;
            }
            notified.await;
        }
    }

    /// How many ASDUs are waiting to be polled as class 1 and class 2.
    pub fn buffered(&self) -> (usize, usize) {
        let q = self.queues.lock().unwrap();
        (q.class1.len() + q.gi.len(), q.class2.len())
    }

    /// Transport identity for the currently open link.
    pub fn peer_info(&self) -> PeerInfo {
        self.security_session
            .lock()
            .unwrap()
            .as_ref()
            .map_or_else(PeerInfo::default, Session::peer)
    }

    /// Report a security observation from an application handler.
    pub fn report_security_event(&self, mut event: Event) {
        if let Some(session) = self.security_session.lock().unwrap().as_ref() {
            session.emit(|| event);
        } else {
            event.protocol = "iec103";
            event.role = "server";
            event.endpoint = self.server_number;
            self.security.emit(|| event);
        }
    }

    /// The address a TCP listener bound to, once it exists.
    pub fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.transporter
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|t| t.listen_addr())
    }

    fn transporter(&self) -> Arc<Transporter> {
        Arc::clone(self.transporter.lock().unwrap().get_or_insert_with(|| {
            Arc::new(Transporter::new(self.config.link_config()).with_security(
                self.security.clone(),
                "iec103",
                "server",
                self.server_number,
            ))
        }))
    }

    /// Bind the TCP listener without waiting for a peer, so
    /// [`Server::listen_addr`] is observable before the first connection.
    pub async fn bind(&self) -> Result<()> {
        if *self.shutdown.borrow() {
            return Err(Error::UseClosedConnection);
        }
        self.transporter().bind().await
    }

    /// Open the line in the background; returns immediately.
    pub fn start(self: &Arc<Self>) -> Result<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let transporter = self.transporter();
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.run_forever(transporter).await;
            this.transporter.lock().unwrap().take();
            this.security.finish().await;
        });
        Ok(())
    }

    /// Stop the server and close the line. It does not wait for running
    /// handlers, so it may be called from one.
    pub fn close(&self) {
        self.shutdown.send_replace(true);
        if !self.started.load(Ordering::Acquire) {
            self.transporter.lock().unwrap().take();
            self.set_security_dispatcher(None);
        }
    }

    async fn run_forever(self: &Arc<Self>, transporter: Arc<Transporter>) {
        let mut shutdown = self.shutdown.subscribe();
        let serial = self.config.transport == TransportType::Serial;

        while !*shutdown.borrow() {
            let opened = tokio::select! {
                _ = shutdown.changed() => return,
                r = transporter.open() => r,
            };
            let mut wait = self.config.transport == TransportType::TcpClient;
            match opened {
                Ok((stream, desc)) => {
                    tracing::debug!(%desc, "line open");
                    self.serve(stream, &mut shutdown).await;
                    tracing::debug!("line closed");
                }
                Err(e) => {
                    self.report_security_event(Event::new(
                        crate::net::dial_failure_kind(&e),
                        Action::Observed,
                        e.to_string(),
                    ));
                    tracing::error!(error = %e, "failed to open the line");
                    wait = true;
                }
            }
            if serial {
                return;
            }
            if wait {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(self.config.reconnect_interval) => {}
                }
            }
        }
    }

    /// Run one connection until it ends.
    async fn serve(self: &Arc<Self>, stream: LinkStream, shutdown: &mut watch::Receiver<bool>) {
        let session = Session::new(
            self.security.clone(),
            "iec103",
            "server",
            self.server_number,
            stream.peer_info(&self.config.serial.address),
        );
        let allowed = tokio::select! {
            _ = shutdown.changed() => return,
            allowed = session.identify() => allowed,
        };
        if !allowed {
            return;
        }
        session.observe_tls();
        session.note(
            Kind::ConnAccepted,
            Action::Observed,
            "FT1.2 transport opened",
        );
        *self.security_session.lock().unwrap() = Some(session.clone());
        // An interrogation belongs to the connection that asked.
        self.queues.lock().unwrap().supersede_gi();
        self.connected.store(true, Ordering::Release);

        let (reader, writer) = tokio::io::split(stream);
        let (tx_frame, mut rx_frame) = mpsc::channel::<Frame>(20);
        let (tx_out, rx_out) = mpsc::channel::<Vec<u8>>(20);
        let (tx_request, mut rx_request) = mpsc::channel::<Request>(HANDLER_QUEUE_SIZE);
        let (stop_tx, stop_rx) = watch::channel(false);

        let endpoint = Arc::clone(self);
        let handler_session = session.clone();
        let mut stop = stop_rx.clone();
        let handler_task = tokio::spawn(async move {
            loop {
                let request = tokio::select! {
                    _ = stop.changed() => break,
                    r = rx_request.recv() => match r { Some(r) => r, None => break },
                };
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = endpoint.handle_request(&handler_session, request) => {},
                }
            }
        });
        let reader_task = tokio::spawn(receive_frames(
            reader,
            tx_frame,
            stop_rx.clone(),
            LINK_ADDR_SIZE,
            session.clone(),
        ));
        let writer_task = tokio::spawn(write_frames(
            writer,
            rx_out,
            stop_rx.clone(),
            crate::cs103::config::DEFAULT_TIMEOUT_RESPONSE_T1,
            session.clone(),
        ));

        let mut link = LinkState::default();
        let mac_watch = session.watch_mac();
        tokio::pin!(mac_watch);
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tx_out.closed() => break,
                _ = tx_request.closed() => break,
                _ = &mut mac_watch => break,
                frame = rx_frame.recv() => {
                    let Some(frame) = frame else { break };
                    tracing::debug!(?frame, "RX frame");
                    if let Some(raw) = self.handle_frame(&mut link, &session, &frame, &tx_request)
                        && tx_out.send(raw).await.is_err()
                    {
                        break;
                    }
                }
            }
        }

        let _ = stop_tx.send(true);
        drop(tx_out);
        let _ = tokio::join!(reader_task, writer_task, handler_task);
        self.connected.store(false, Ordering::Release);
        self.link_active.store(false, Ordering::Release);
        session.note(Kind::ConnClosed, Action::Observed, "FT1.2 transport closed");
        *self.security_session.lock().unwrap() = None;
    }

    /// Process one frame and return the octets to answer with, or `None` when
    /// the frame gets no answer.
    fn handle_frame(
        &self,
        link: &mut LinkState,
        session: &Session,
        frame: &Frame,
        requests: &mpsc::Sender<Request>,
    ) -> Option<Vec<u8>> {
        // A single character is another device answering on a shared line.
        let ctrl = frame.control()?;
        let addr = frame.link_addr().unwrap_or(0);
        let note = |kind, action, detail: &str| {
            session.link_event(kind, action, detail, Some(addr));
        };
        let broadcast = addr == u16::from(GLOBAL_COMMON_ADDR);
        if addr != u16::from(self.config.link_address) && !broadcast {
            note(
                Kind::LinkForeignAddress,
                Action::Ignored,
                "frame addressed to another station",
            );
            return None;
        }
        if !ctrl.prm {
            note(
                Kind::LinkWrongPrm,
                Action::Ignored,
                "secondary frame at a secondary station",
            );
            return None;
        }
        if broadcast {
            // All devices would answer at once, so only SEND/NO REPLY is taken.
            if ctrl.fun == prim_fc::USER_DATA_NO_CONF {
                self.dispatch(session, frame, true, requests);
            } else {
                note(
                    Kind::LinkBroadcastReply,
                    Action::Ignored,
                    "broadcast requested a link response",
                );
            }
            return None;
        }

        if !ctrl.fcv {
            return match ctrl.fun {
                prim_fc::RESET_LINK => self.reset(session, addr, Cause::RESET_CU),
                PRIM_FC_RESET_FCB => self.reset(session, addr, Cause::RESET_FCB),
                prim_fc::REQ_STATUS => {
                    let acd = self.queues.lock().unwrap().class1_pending();
                    self.fixed(sec_fc::RESP_STATUS, acd)
                }
                prim_fc::USER_DATA_NO_CONF => {
                    self.dispatch(session, frame, false, requests);
                    None
                }
                // Without a valid FCB a repetition cannot be told from a new
                // frame, and data would be lost or a command run twice.
                prim_fc::USER_DATA_CONF | prim_fc::REQ_DATA1 | prim_fc::REQ_DATA2 => {
                    note(Kind::ProtoCs101Fcv, Action::Ignored, "FCV=0");
                    None
                }
                _ => self.not_implemented(session, addr),
            };
        }

        // The FCB means nothing before the first reset. Silence makes the
        // master give up and reset the link, where an answer could keep it from
        // doing so.
        if !self.is_link_active() {
            tracing::debug!(%ctrl, "ignored, the link has not been reset yet");
            return None;
        }
        // The FCB alternates over all frames with FCV=1. One that does not is
        // the repetition of a frame whose answer got lost: answer the same
        // again. With nothing answered since the reset it cannot be one.
        if ctrl.fcb != link.fcb_expected && link.last_response.is_some() {
            note(
                Kind::SeqFcbRepeat,
                Action::Observed,
                "repeated frame count bit",
            );
            return link.last_response.clone();
        }

        let response = match ctrl.fun {
            prim_fc::USER_DATA_CONF => {
                // Only this task adds to the queue, so room seen here lasts.
                if requests.capacity() == 0 {
                    // The FCB stays, so the repetition is taken as new.
                    tracing::warn!("handlers are busy, answering NACK");
                    let acd = self.queues.lock().unwrap().class1_pending();
                    return self.fixed(sec_fc::CONF_NACK, acd);
                }
                self.dispatch(session, frame, false, requests);
                let acd = self.queues.lock().unwrap().class1_pending();
                self.fixed(sec_fc::CONF_ACK, acd)
            }
            prim_fc::REQ_DATA1 => self.poll_response(1),
            prim_fc::REQ_DATA2 => self.poll_response(2),
            _ => self.not_implemented(session, addr),
        };
        link.fcb_expected = !ctrl.fcb;
        link.last_response.clone_from(&response);
        response
    }

    /// Handle both resets. The reset of the communication unit also discards
    /// what waits to be polled.
    ///
    /// The frame count bit starts over, so the caller's [`LinkState`] needs no
    /// update: a response cached from before the reset is only replayed for a
    /// frame whose FCB is unexpected.
    fn reset(&self, session: &Session, addr: u16, cause: Cause) -> Option<Vec<u8>> {
        session.link_event(
            Kind::CtrlLinkReset,
            Action::Observed,
            "the primary reset the link",
            Some(addr),
        );
        if cause == Cause::RESET_CU {
            let mut q = self.queues.lock().unwrap();
            q.class1.clear();
            q.class2.clear();
            q.supersede_gi();
        }
        if let Err(e) = self.send_identification(cause) {
            tracing::warn!(error = %e, "no identification queued");
        }
        self.link_active.store(true, Ordering::Release);
        self.active_notify.notify_waiters();
        let acd = self.queues.lock().unwrap().class1_pending();
        self.fixed(sec_fc::CONF_ACK, acd)
    }

    fn not_implemented(&self, session: &Session, addr: u16) -> Option<Vec<u8>> {
        session.link_event(
            Kind::ProtoCs101Function,
            Action::Rejected,
            "unsupported primary link function",
            Some(addr),
        );
        self.fixed(sec_fc::RESP_LINK_NI, false)
    }

    /// Encode a fixed length answer.
    fn fixed(&self, fun: u8, acd: bool) -> Option<Vec<u8>> {
        encode(&Frame::Fixed {
            control: ControlField::secondary(fun, acd, false),
            link_addr: u16::from(self.config.link_address),
        })
    }

    /// Answer a class 1 or class 2 poll. A class 2 poll does not get class 1
    /// data: ACD tells the master to ask for it.
    fn poll_response(&self, class: u8) -> Option<Vec<u8>> {
        let (queued, acd) = {
            let mut q = self.queues.lock().unwrap();
            let queued = if class == 2 {
                q.class2.pop_front()
            } else {
                q.class1.pop_front().or_else(|| q.gi.pop_front())
            };
            (queued, q.class1_pending())
        };
        match queued {
            None => self.fixed(sec_fc::USER_DATA_NO_REP, acd),
            Some(queued) => encode(&Frame::Variable {
                control: ControlField::secondary(sec_fc::USER_DATA_CONF, acd, false),
                link_addr: u16::from(self.config.link_address),
                asdu: queued.raw,
            }),
        }
    }

    /// Decode user data and pass it to the handlers.
    fn dispatch(
        &self,
        session: &Session,
        frame: &Frame,
        broadcast: bool,
        requests: &mpsc::Sender<Request>,
    ) {
        let raw = frame.asdu().unwrap_or_default();
        let a = match Asdu::unmarshal_binary(raw) {
            Ok(a) => a.with_time_zone(self.config.time_zone),
            Err(e) => {
                tracing::warn!(error = %e, "discarding undecodable ASDU");
                session.invalid_asdu(&e, raw, frame.link_addr());
                return;
            }
        };
        if a.common_addr != self.config.link_address && a.common_addr != GLOBAL_COMMON_ADDR {
            asdu_event(
                session,
                Kind::AccessUnknownCa,
                Action::Ignored,
                "ASDU for another common address",
                &a,
            );
            return;
        }
        if broadcast && a.type_id != TypeId::TIME_SYNC {
            asdu_event(
                session,
                Kind::AccessBroadcastMisuse,
                Action::Ignored,
                "only time synchronization may be broadcast",
                &a,
            );
            return;
        }
        let gi_generation = if a.type_id == TypeId::GENERAL_INTERROGATION {
            self.queues.lock().unwrap().supersede_gi()
        } else {
            0
        };
        let request = Request {
            asdu: a,
            no_reply: broadcast,
            gi_generation,
        };
        // Only unconfirmed data can get here with the queue full.
        if requests.try_send(request).is_err() {
            session.note(Kind::DosRxBacklog, Action::Ignored, "ASDU queue is full");
        }
    }

    async fn handle_request(&self, session: &Session, request: Request) {
        if let Err(e) = self.handler.asdu_all(self, &request.asdu).await {
            tracing::warn!(error = %e, "asdu_all handler failed");
        }
        if let Err(e) = self.route(session, &request).await {
            tracing::warn!(asdu = %request.asdu, error = %e, "server handler failed");
        }
    }

    async fn route(&self, session: &Session, request: &Request) -> Result<()> {
        let a = &request.asdu;
        let invalid = |e: &Error| session.invalid_asdu(e, &a.info_obj, None);
        match a.type_id {
            TypeId::TIME_SYNC => {
                let time = a.get_time_sync().inspect_err(invalid)?;
                asdu_event(
                    session,
                    Kind::CtrlClockSync,
                    Action::Observed,
                    "clock synchronisation",
                    a,
                );
                let Some(time) = time else {
                    tracing::warn!("ignoring a time synchronization marked invalid");
                    return Ok(());
                };
                self.handler.time_sync(self, time).await?;
                if request.no_reply {
                    return Ok(());
                }
                let variable = VariableStruct {
                    number: 1,
                    is_sequence: true,
                };
                let mut reply = Asdu::new(
                    TypeId::TIME_SYNC,
                    variable,
                    Cause::TIME_SYNC,
                    self.config.link_address,
                );
                reply.append(&a.info_obj);
                self.reply(&reply)
            }
            TypeId::GENERAL_INTERROGATION => {
                let scn = a.get_general_interrogation().inspect_err(invalid)?;
                asdu_event(
                    session,
                    Kind::CtrlInterrogation,
                    Action::Observed,
                    "general interrogation",
                    a,
                );
                // There is no negative answer; ending a failed interrogation
                // would tell the master that it has the complete state.
                let infos = self.handler.interrogation(self, scn).await?;
                self.queue_gi(request.gi_generation, scn, &infos)
            }
            TypeId::GENERAL_COMMAND => {
                let cmd = a.get_general_command().inspect_err(invalid)?;
                let result = match cmd.dco {
                    Dco::Invalid => Err(Error::CommandRefused),
                    _ => self.handler.command(self, cmd).await,
                };
                let (kind, action, cause) = match &result {
                    Ok(()) => (Kind::CmdReceived, Action::Observed, Cause::COMMAND_ACK_POS),
                    Err(_) => (Kind::CmdRejected, Action::Rejected, Cause::COMMAND_ACK_NEG),
                };
                session.emit(|| {
                    let mut event = Event::new(
                        kind,
                        action,
                        format!("general command FUN={} INF={}", cmd.fun, cmd.inf),
                    );
                    event.common_addr = Some(u16::from(a.common_addr));
                    event.value = Some(cmd.dco.to_string());
                    event
                });
                // DCO and DPI use the same values for off and on.
                let ack = TimeTaggedInfo {
                    fun: cmd.fun,
                    inf: cmd.inf,
                    dpi: Dpi::parse(cmd.dco.value()),
                    time: Some(Utc::now()),
                    sin: cmd.rii,
                    ..Default::default()
                };
                self.reply(&Asdu::time_tagged(
                    self.config.link_address,
                    cause,
                    &ack,
                    self.config.time_zone,
                ))?;
                result
            }
            _ => self.handler.asdu(self, a).await,
        }
    }

    /// Buffer the answer to an interrogation, unless a newer one, a reset or a
    /// new connection has made it obsolete.
    fn queue_gi(&self, generation: u64, scn: u8, infos: &[TimeTaggedInfo]) -> Result<()> {
        let ca = self.config.link_address;
        let mut out = infos
            .iter()
            .map(|info| {
                Queued::new(&Asdu::time_tagged(
                    ca,
                    Cause::GI,
                    info,
                    self.config.time_zone,
                ))
            })
            .collect::<Result<VecDeque<_>>>()?;
        out.push_back(Queued::new(&Asdu::gi_termination(ca, scn))?);
        let mut q = self.queues.lock().unwrap();
        if generation == q.gi_generation {
            q.gi = out;
        }
        Ok(())
    }

    /// Buffer an answer of the server itself. It may use twice the space of
    /// events, so that events do not crowd out answers.
    fn reply(&self, a: &Asdu) -> Result<()> {
        self.enqueue_class1(a, 2 * self.config.max_queue_size)
    }

    fn enqueue_class1(&self, a: &Asdu, limit: usize) -> Result<()> {
        let queued = Queued::new(a)?;
        let mut q = self.queues.lock().unwrap();
        if q.class1.len() >= limit {
            return Err(Error::SendQueueFull);
        }
        q.class1.push_back(queued);
        Ok(())
    }
}

impl<H: ServerHandler> Device for Server<H> {
    fn common_addr(&self) -> u8 {
        self.config.link_address
    }

    fn time_zone(&self) -> TimeZone {
        self.config.time_zone
    }

    fn send(&self, a: Asdu) -> Result<()> {
        if !self.is_connected() {
            return Err(Error::UseClosedConnection);
        }
        if a.coa != Cause::CYCLIC {
            return self.enqueue_class1(&a, self.config.max_queue_size);
        }
        let queued = Queued::new(&a)?;
        let mut q = self.queues.lock().unwrap();
        let waiting = q.class2.iter_mut().find(|old| {
            (old.type_id, old.fun, old.inf) == (queued.type_id, queued.fun, queued.inf)
        });
        if let Some(old) = waiting {
            *old = queued;
        } else if q.class2.len() >= self.config.max_queue_size {
            return Err(Error::SendQueueFull);
        } else {
            q.class2.push_back(queued);
        }
        Ok(())
    }

    fn send_identification(&self, cause: Cause) -> Result<()> {
        let mut info = self.config.identification.clone();
        info.inf = match cause {
            Cause::RESET_FCB => inf::RESET_FCB,
            Cause::RESET_CU => inf::RESET_CU,
            Cause::START_RESTART => inf::START_RESTART,
            Cause::POWER_ON => inf::POWER_ON,
            _ => return Err(Error::CmdCause),
        };
        self.reply(&Asdu::identification(
            self.config.link_address,
            cause,
            &info,
        )?)
    }
}

fn asdu_event(session: &Session, kind: Kind, action: Action, detail: &str, a: &Asdu) {
    session.emit(|| {
        let mut event = Event::new(kind, action, detail);
        event.common_addr = Some(u16::from(a.common_addr));
        event
    });
}

fn encode(frame: &Frame) -> Option<Vec<u8>> {
    // Queued ASDUs are checked when they are sent, so this does not fail.
    frame
        .marshal(LINK_ADDR_SIZE)
        .inspect_err(|e| tracing::error!(error = %e, "failed to encode a frame"))
        .ok()
}

#[cfg(test)]
mod tests;
