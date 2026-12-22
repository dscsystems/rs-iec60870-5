// Copyright (c) 2026 Ricardo Olsen / DSC Systems. All rights reserved.
// Source-available under the DSC Systems Source-Available License; see LICENSE.

//! The IEC 60870-5-101 secondary station (outstation / slave).
//!
//! The server answers the link procedure by itself — status, reset, test, and
//! FCB duplicate detection with retransmission of the previous response — and
//! dispatches received ASDUs to a [`ServerHandler`].
//!
//! In **unbalanced** mode [`Connect::send`] buffers: causes `Periodic` and
//! `Background` go to the class 2 buffer, everything else to class 1, and the
//! primary collects them when it polls. Pending class 1 data is announced with
//! the ACD bit on every response, which makes a standard master issue a class 1
//! request. The standard forbids unsolicited transmission here.
//!
//! In **balanced** mode the station also runs a primary role and transmits
//! queued ASDUs as confirmed user data on its own.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc, watch};

use crate::asdu::{Asdu, Cause, Connect, PARAMS_STANDARD_101, Params};
use crate::cs101::config::Config;
use crate::cs101::frame::{ControlField, Frame, fcv_required, prim_fc, sec_fc};
use crate::cs101::handler::{ServerHandler, dispatch_server};
use crate::cs101::transport::{LinkStream, Transporter};
use crate::error::{Error, Result};
use crate::secevent::{Action, Event, Kind, PeerInfo, Security, Session, endpoint_security};

/// Buffers and flags shared between the application and the protocol task.
struct Shared {
    params: Params,
    max_queue: usize,
    balanced: bool,
    connected: AtomicBool,
    link_active: AtomicBool,
    /// Events and everything not cyclic; announced with the ACD bit.
    class1: Mutex<VecDeque<Asdu>>,
    /// Cyclic and background data.
    class2: Mutex<VecDeque<Asdu>>,
    /// Balanced mode: ASDUs to transmit from this station's primary role.
    prim_queue: Mutex<VecDeque<Asdu>>,
    active_notify: Notify,
}

impl Shared {
    fn class1_pending(&self) -> bool {
        !self.class1.lock().unwrap().is_empty()
    }

    /// Take the next buffered ASDU for a class 1 or class 2 request, falling
    /// back to the other class when the requested one is empty — permitted by
    /// IEC 60870-5-101, subclass 6.6.
    fn pop_class(&self, class: u8) -> Option<Asdu> {
        let (first, second) = if class == 2 {
            (&self.class2, &self.class1)
        } else {
            (&self.class1, &self.class2)
        };
        if let Some(a) = first.lock().unwrap().pop_front() {
            return Some(a);
        }
        second.lock().unwrap().pop_front()
    }
}

/// An IEC 60870-5-101 secondary station.
///
/// Implements [`Connect`], so every [`ConnectExt`](crate::asdu::ConnectExt)
/// helper works against it.
pub struct Server<H: ServerHandler> {
    security: Arc<Security>,
    security_session: Mutex<Option<Session>>,
    config: Config,
    handler: Arc<H>,
    shared: Arc<Shared>,
    shutdown: watch::Sender<bool>,
    started: AtomicBool,
    server_number: usize,
    reconnect_interval: Duration,
    transporter: Mutex<Option<Arc<Transporter>>>,
}

impl<H: ServerHandler> Server<H> {
    endpoint_security!();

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
            event.protocol = "iec101";
            event.role = "server";
            event.endpoint = self.server_number;
            self.security.emit(|| event);
        }
    }

    /// Build a secondary station with the default configuration and
    /// [`PARAMS_STANDARD_101`] parameters.
    pub fn new(handler: H) -> Arc<Self> {
        let config = Config::default();
        Arc::new(Server {
            security: Arc::new(Security::default()),
            security_session: Mutex::new(None),
            shared: Arc::new(Shared {
                params: PARAMS_STANDARD_101,
                max_queue: config.max_send_queue_size,
                balanced: config.is_balanced(),
                connected: AtomicBool::new(false),
                link_active: AtomicBool::new(false),
                class1: Mutex::new(VecDeque::new()),
                class2: Mutex::new(VecDeque::new()),
                prim_queue: Mutex::new(VecDeque::new()),
                active_notify: Notify::new(),
            }),
            config,
            handler: Arc::new(handler),
            shutdown: watch::channel(false).0,
            started: AtomicBool::new(false),
            server_number: 0,
            reconnect_interval: Duration::from_secs(60),
            transporter: Mutex::new(None),
        })
    }

    /// Set the link configuration. Rejected if invalid. Call before `start`.
    pub fn with_config(mut self: Arc<Self>, mut config: Config) -> Result<Arc<Self>> {
        config.valid()?;
        let s = Arc::get_mut(&mut self).ok_or(Error::Config("configure before starting"))?;
        let shared =
            Arc::get_mut(&mut s.shared).ok_or(Error::Config("configure before starting"))?;
        shared.max_queue = config.max_send_queue_size;
        shared.balanced = config.is_balanced();
        s.config = config;
        Ok(self)
    }

    /// Set the ASDU parameters; invalid values fall back to
    /// [`PARAMS_STANDARD_101`]. Call before `start`.
    pub fn with_params(mut self: Arc<Self>, params: Params) -> Arc<Self> {
        {
            let s = Arc::get_mut(&mut self).expect("configure before starting");
            let shared = Arc::get_mut(&mut s.shared).expect("configure before starting");
            shared.params = if params.valid().is_ok() {
                params
            } else {
                PARAMS_STANDARD_101
            };
        }
        self
    }

    /// Set the retry interval used by the TCP transports after a failed open.
    pub fn with_reconnect_interval(mut self: Arc<Self>, interval: Duration) -> Arc<Self> {
        if !interval.is_zero() {
            let s = Arc::get_mut(&mut self).expect("configure before starting");
            s.reconnect_interval = interval;
        }
        self
    }

    /// Set the index reported to `ServerHandler::asdu_all`.
    pub fn with_server_number(mut self: Arc<Self>, n: usize) -> Arc<Self> {
        let s = Arc::get_mut(&mut self).expect("configure before starting");
        s.server_number = n;
        self
    }

    /// The ASDU parameters in use.
    pub fn params(&self) -> Params {
        self.shared.params
    }

    /// Whether the transport is open.
    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    /// Whether the link layer has been activated.
    ///
    /// In unbalanced mode this means the primary reset the link; in balanced
    /// mode it means the transport is open.
    pub fn is_link_active(&self) -> bool {
        if self.shared.balanced {
            self.is_connected()
        } else {
            self.is_connected() && self.shared.link_active.load(Ordering::Acquire)
        }
    }

    /// Wait until the link layer becomes active.
    pub async fn wait_link_active(&self) {
        loop {
            let notified = self.shared.active_notify.notified();
            if self.is_link_active() {
                return;
            }
            notified.await;
        }
    }

    /// The address a TCP listener bound to, once it exists.
    ///
    /// Useful with [`TransportType::TcpServer`](crate::cs101::TransportType)
    /// and port 0.
    pub fn listen_addr(&self) -> Option<std::net::SocketAddr> {
        self.transporter
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|t| t.listen_addr())
    }

    /// How many ASDUs are waiting in the class 1 and class 2 buffers.
    pub fn buffered(&self) -> (usize, usize) {
        (
            self.shared.class1.lock().unwrap().len(),
            self.shared.class2.lock().unwrap().len(),
        )
    }

    /// Open the line in the background; returns immediately.
    pub fn start(self: &Arc<Self>) -> Result<()> {
        let mut cfg = self.config.clone();
        cfg.valid()?;
        if self.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        // Reuse the transporter `bind` may already have created, so a listener
        // bound to an ephemeral port keeps the port the caller observed.
        let transporter = {
            let mut guard = self.transporter.lock().unwrap();
            if guard.is_none() {
                *guard = Some(Arc::new(Transporter::new(cfg).with_security(
                    self.security.clone(),
                    "iec101",
                    "server",
                    self.server_number,
                )));
            }
            Arc::clone(guard.as_ref().expect("just set"))
        };

        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.run_forever(transporter).await;
            this.transporter.lock().unwrap().take();
            this.security.finish().await;
        });
        Ok(())
    }

    /// Bind the TCP listener without waiting for a peer, so
    /// [`Server::listen_addr`] is observable before the first connection.
    pub async fn bind(self: &Arc<Self>) -> Result<()> {
        let mut cfg = self.config.clone();
        cfg.valid()?;
        let t = {
            let mut guard = self.transporter.lock().unwrap();
            if *self.shutdown.borrow() {
                return Err(Error::UseClosedConnection);
            }
            if guard.is_none() {
                *guard = Some(Arc::new(Transporter::new(cfg).with_security(
                    self.security.clone(),
                    "iec101",
                    "server",
                    self.server_number,
                )));
            }
            Arc::clone(guard.as_ref().expect("just set"))
        };
        t.bind().await
    }

    /// Stop the server and close the line.
    pub fn close(&self) {
        self.shutdown.send_replace(true);
        if !self.started.load(Ordering::Acquire) {
            self.transporter.lock().unwrap().take();
            self.set_security_dispatcher(None);
        }
    }

    async fn run_forever(self: &Arc<Self>, transporter: Arc<Transporter>) {
        let mut shutdown = self.shutdown.subscribe();
        let serial = self.config.transport == crate::cs101::TransportType::Serial;

        loop {
            if *shutdown.borrow() {
                return;
            }

            let opened = tokio::select! {
                _ = shutdown.changed() => return,
                r = transporter.open() => r,
            };

            let (stream, desc) = match opened {
                Ok(v) => v,
                Err(e) => {
                    self.report_security_event(Event::new(
                        crate::net::dial_failure_kind(&e),
                        Action::Observed,
                        e.to_string(),
                    ));
                    tracing::error!(error = %e, "failed to open the line");
                    // A serial port is opened once; a TCP transport retries.
                    if serial {
                        return;
                    }
                    tokio::select! {
                        _ = shutdown.changed() => return,
                        _ = tokio::time::sleep(self.reconnect_interval) => continue,
                    }
                }
            };
            tracing::debug!(%desc, "line open");
            let session = Session::new(
                self.security.clone(),
                "iec101",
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

            self.shared.connected.store(true, Ordering::Release);
            self.run_link(stream, &session, &mut shutdown).await;
            self.shared.connected.store(false, Ordering::Release);
            self.shared.link_active.store(false, Ordering::Release);
            self.handler.on_connection_lost(self.as_connect()).await;
            session.note(Kind::ConnClosed, Action::Observed, "FT1.2 transport closed");
            *self.security_session.lock().unwrap() = None;

            tracing::debug!("line closed");

            if serial || *shutdown.borrow() {
                return;
            }
        }
    }

    fn as_connect(&self) -> &dyn Connect {
        self
    }

    async fn run_link(
        self: &Arc<Self>,
        stream: LinkStream,
        session: &Session,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        let cfg = &self.config;
        let addr_size = cfg.link_addr_size;

        let (reader, writer) = tokio::io::split(stream);
        let (tx_frame, mut rx_frame) = mpsc::channel::<Frame>(20);
        let (tx_out, rx_out) = mpsc::channel::<Vec<u8>>(20);
        let (stop_tx, stop_rx) = watch::channel(false);

        // Application handlers may wait for outgoing queue room. Run them in
        // order outside the link driver so acknowledgements and polls continue.
        let (asdu_tx, mut asdu_rx) = mpsc::channel::<Asdu>(256);
        let endpoint = Arc::clone(self);
        let mut stop = stop_rx.clone();
        let dispatcher_task = tokio::spawn(async move {
            loop {
                let pack = tokio::select! {
                    _ = stop.changed() => break,
                    pack = asdu_rx.recv() => match pack { Some(pack) => pack, None => break },
                };
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = dispatch_server(&*endpoint.handler, endpoint.as_connect(), &pack, endpoint.server_number) => {},
                }
            }
        });

        let reader_task = tokio::spawn(super::transport::receive_frames(
            reader,
            tx_frame,
            stop_rx.clone(),
            addr_size,
            session.clone(),
        ));
        let writer_task = tokio::spawn(super::transport::write_frames(
            writer,
            rx_out,
            stop_rx.clone(),
            cfg.timeout_response_t1,
            session.clone(),
        ));

        let mut link = SecondaryState::new(cfg, tx_out.clone());
        link.security = Some(session.clone());
        let mac_watch = session.watch_mac();
        tokio::pin!(mac_watch);
        let mut tick_at = Instant::now() + cfg.timeout_send_link_msg;
        let mut inspector = crate::secevent::Inspector::default();

        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tx_out.closed() => break,
                _ = &mut mac_watch => break,

                frame = rx_frame.recv() => {
                    let Some(frame) = frame else { break };
                    tracing::debug!(?frame, "RX frame");
                    // Only this loop adds to the handler queue, so room seen
                    // here is still there when the ASDU is queued.
                    link.busy = asdu_tx.capacity() == 0;
                    let outcome = link.handle_frame(&frame, &self.shared, cfg).await;

                    if outcome.link_became_active {
                        self.shared.link_active.store(true, Ordering::Release);
                        self.shared.active_notify.notify_waiters();
                        self.handler.on_link_active(self.as_connect()).await;
                    }
                    if let Some(raw) = outcome.asdu {
                        match Asdu::unmarshal_binary(self.shared.params, &raw) {
                            Ok(pack) => {
                                use crate::secevent::Decision;
                                match inspector.inspect(session, &pack, &raw) {
                                    Decision::Deliver => {
                                        match asdu_tx.try_send(pack) {
                                            Ok(()) => {}
                                            // Only data that cannot be refused at the link layer
                                            // (broadcast, SEND/NO REPLY) gets here with no room.
                                            Err(mpsc::error::TrySendError::Full(pack)) => {
                                                session.note(Kind::DosRxBacklog, Action::Ignored, "ASDU queue is full");
                                                tracing::warn!(asdu = %pack, "handlers are busy, dropping unconfirmed ASDU");
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                                        }
                                    }
                                    Decision::Reply(cause) if !pack.is_global() => {
                                        if self.send(Decision::reply(&pack, cause)).await.is_err() {
                                            session.note(Kind::DosTxBacklog, Action::Disconnected, "cannot queue a policy rejection");
                                            break;
                                        }
                                    }
                                    // A broadcast request must never elicit a reply.
                                    Decision::Reply(_) => {},
                                    Decision::Disconnect => break,
                                }
                            }
                            Err(e) => {
                                session.invalid_asdu(&e, &raw, frame.link_addr());
                                tracing::warn!(error = %e, "discarding undecodable ASDU");
                            }
                        }
                    }
                }

                _ = tokio::time::sleep_until(tick_at.into()) => {
                    tick_at = Instant::now() + cfg.timeout_send_link_msg;
                    if self.shared.balanced {
                        link.prim_tick(&self.shared, cfg).await;
                    }
                }
            }
        }

        let _ = stop_tx.send(true);
        drop(tx_out);
        let _ = tokio::join!(reader_task, writer_task, dispatcher_task);
    }
}

#[async_trait::async_trait]
impl<H: ServerHandler> Connect for Server<H> {
    fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.peer_info().addr
    }

    fn peer_info(&self) -> PeerInfo {
        self.peer_info()
    }

    fn report_security_event(&self, event: Event) {
        self.report_security_event(event);
    }

    fn params(&self) -> Params {
        self.shared.params
    }

    /// Buffer an ASDU for delivery to the primary station.
    ///
    /// Unbalanced: `Periodic` and `Background` go to class 2, everything else
    /// to class 1. Balanced: queued for spontaneous transmission.
    async fn send(&self, a: Asdu) -> Result<()> {
        if !self.is_connected() {
            return Err(Error::UseClosedConnection);
        }
        // Tell the caller now; the protocol loop could only drop it.
        a.marshal_binary()?;
        let queue = if self.shared.balanced {
            &self.shared.prim_queue
        } else if a.coa().cause == Cause::PERIODIC || a.coa().cause == Cause::BACKGROUND {
            &self.shared.class2
        } else {
            &self.shared.class1
        };
        let mut q = queue.lock().unwrap();
        if q.len() >= self.shared.max_queue {
            return Err(Error::SendQueueFull);
        }
        q.push_back(a);
        Ok(())
    }
}

/// What handling one received frame produced.
#[derive(Default)]
struct Outcome {
    /// The link layer was just reset and is now active.
    link_became_active: bool,
    /// A user data ASDU to dispatch to the handler.
    asdu: Option<Vec<u8>>,
}

/// The secondary-role link state machine, plus the balanced-mode primary role.
struct SecondaryState {
    security: Option<Session>,
    link_addr: u16,
    addr_size: u8,
    /// Acknowledge with `E5` where the standard allows it.
    single_char_ack: bool,
    /// No room for more user data: the handlers have fallen behind.
    busy: bool,
    /// The FCB expected on the primary's next FCV frame.
    fcb_expected: bool,
    /// The last response sent, retransmitted when a request is repeated.
    last_resp: Option<Frame>,
    out: mpsc::Sender<Vec<u8>>,

    // -- balanced mode primary role --
    prim_out: Option<Frame>,
    prim_out_ctrl: ControlField,
    prim_fcb: bool,
    prim_active: bool,
    prim_retry: u32,
    prim_deadline: Option<Instant>,
    prim_next_init: Instant,
}

impl SecondaryState {
    fn new(cfg: &Config, out: mpsc::Sender<Vec<u8>>) -> SecondaryState {
        SecondaryState {
            security: None,
            link_addr: cfg.link_address,
            addr_size: cfg.link_addr_size,
            single_char_ack: cfg.use_single_char_ack,
            busy: false,
            fcb_expected: true,
            last_resp: None,
            out,
            prim_out: None,
            prim_out_ctrl: ControlField::default(),
            prim_fcb: false,
            prim_active: false,
            prim_retry: 0,
            prim_deadline: None,
            prim_next_init: Instant::now(),
        }
    }

    fn link_event(&self, kind: Kind, action: Action, detail: &str, addr: Option<u16>) {
        if let Some(session) = &self.security {
            session.link_event(kind, action, detail, addr);
        }
    }

    async fn write(&self, frame: &Frame) -> bool {
        match frame.marshal(self.addr_size) {
            Ok(raw) => self.out.send(raw).await.is_ok(),
            Err(e) => {
                tracing::error!(error = %e, "failed to encode a frame");
                false
            }
        }
    }

    /// Send a response and remember it, so a repeated request (FCB mismatch)
    /// is answered with exactly the same frame.
    async fn send_resp(&mut self, frame: Frame) -> bool {
        self.last_resp = Some(frame.clone());
        self.write(&frame).await
    }

    fn sec_frame(&self, fun: u8, acd: bool) -> Frame {
        Frame::Fixed {
            // The secondary never sets DIR; station B keeps it clear.
            control: ControlField::secondary(fun, acd, false),
            link_addr: self.link_addr,
        }
    }

    /// A fixed-length response, or the single character `E5` in its place
    /// when that is configured and nothing is lost by it.
    ///
    /// `E5` has no control field, so it cannot carry the access demand bit:
    /// with class 1 data waiting the fixed-length frame is sent regardless,
    /// or the primary would never learn that it should ask for it.
    fn ack_frame(&self, fun: u8, acd: bool) -> Frame {
        if self.single_char_ack && !acd {
            Frame::SingleCharAck
        } else {
            self.sec_frame(fun, acd)
        }
    }

    async fn send_link_ack(&mut self, shared: &Shared) -> bool {
        let f = self.ack_frame(sec_fc::CONF_ACK, shared.class1_pending());
        self.send_resp(f).await
    }

    async fn send_link_status(&mut self, shared: &Shared) -> bool {
        let f = self.sec_frame(sec_fc::RESP_STATUS, shared.class1_pending());
        self.send_resp(f).await
    }

    /// Answer a class 1 or class 2 poll with buffered data, or with
    /// "requested data not available" when there is none.
    async fn respond_class_data(&mut self, class: u8, shared: &Shared) -> bool {
        let Some(a) = shared.pop_class(class) else {
            tracing::debug!(class, "no data buffered, answering FC 9");
            let f = self.ack_frame(sec_fc::USER_DATA_NO_REP, false);
            return self.send_resp(f).await;
        };

        let raw = match a.marshal_binary() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "dropping a buffered ASDU that cannot be encoded");
                let f = self.sec_frame(sec_fc::USER_DATA_NO_REP, shared.class1_pending());
                return self.send_resp(f).await;
            }
        };
        tracing::debug!(class, asdu = %a, "answering the poll with user data");
        let f = Frame::Variable {
            control: ControlField::secondary(
                sec_fc::USER_DATA_CONF,
                shared.class1_pending(),
                false,
            ),
            link_addr: self.link_addr,
            asdu: raw,
        };
        self.send_resp(f).await
    }

    /// The broadcast link address for the configured address width, or `None`
    /// when the frames carry no link address at all.
    fn broadcast_addr(&self) -> Option<u16> {
        match self.addr_size {
            1 => Some(0x00ff),
            2 => Some(0xffff),
            _ => None,
        }
    }

    /// True when `addr` addresses this station, including the broadcast address.
    fn addressed_to_us(&self, addr: u16) -> bool {
        let Some(broadcast) = self.broadcast_addr() else {
            return true;
        };
        addr == self.link_addr || addr == broadcast
    }

    async fn handle_frame(&mut self, frame: &Frame, shared: &Shared, cfg: &Config) -> Outcome {
        let mut out = Outcome::default();

        // A single-character acknowledgement only makes sense as a confirmation
        // of this station's primary role in balanced mode.
        if matches!(frame, Frame::SingleCharAck) {
            if cfg.is_balanced() {
                self.prim_confirm(true);
            } else {
                tracing::warn!("single character ack received by an unbalanced secondary; ignored");
            }
            return out;
        }

        let addr = frame.link_addr().unwrap_or(0);
        if self.addr_size > 0 && !self.addressed_to_us(addr) {
            self.link_event(
                Kind::LinkForeignAddress,
                Action::Ignored,
                "frame addressed to another station",
                Some(addr),
            );
            // Not for us: another station on the multi-drop line will answer.
            return out;
        }
        let ctrl = frame.control().expect("not a single character ack");
        let broadcast = self.broadcast_addr() == Some(addr);

        if !ctrl.prm {
            if cfg.is_balanced() {
                self.handle_peer_secondary_frame(ctrl, cfg);
            } else {
                tracing::warn!("ignoring a frame with PRM=0");
                self.link_event(
                    Kind::LinkWrongPrm,
                    Action::Ignored,
                    "secondary frame on an unbalanced secondary",
                    Some(addr),
                );
            }
            return out;
        }

        // The broadcast address is only used with SEND/NO REPLY, because every
        // station on the line would answer at once and the replies would
        // collide. See IEC 60870-5-2, subclass 5.1.1. Unconfirmed user data is
        // still acted on; anything else addressed to all stations is not a
        // service the standard defines, and is dropped rather than answered.
        if broadcast {
            if ctrl.fun == prim_fc::USER_DATA_NO_CONF {
                out.asdu = frame.asdu().map(|a| a.to_vec());
            } else {
                tracing::warn!(%ctrl, "broadcast frame is not SEND/NO REPLY, ignored");
                self.link_event(
                    Kind::LinkBroadcastReply,
                    Action::Ignored,
                    "broadcast requested a link response",
                    Some(addr),
                );
            }
            return out;
        }

        // A frame whose FCV contradicts its function code was not produced by a
        // conforming primary. It is not answered, and above all it must not
        // move the frame count bit, or the next genuine frame would look like
        // a repeat and be answered from the cache instead of acted on.
        if fcv_required(ctrl.fun).is_some_and(|fcv| fcv != ctrl.fcv) {
            tracing::warn!(%ctrl, "FCV does not match the function code, frame ignored");
            self.link_event(
                Kind::ProtoCs101Fcv,
                Action::Ignored,
                "FCV contradicts the function code",
                Some(addr),
            );
            return out;
        }

        // Duplicate detection: the FCB alternates on every FCV frame,
        // whatever the function code. A mismatch means the primary repeated
        // itself, so repeat the previous response without acting on it again.
        // See IEC 60870-5-2, subclass 5.1.2.
        if ctrl.fcv {
            if ctrl.fcb != self.fcb_expected {
                self.link_event(
                    Kind::SeqFcbRepeat,
                    Action::Observed,
                    "repeated frame count bit",
                    Some(addr),
                );
                tracing::warn!(
                    expected = self.fcb_expected,
                    "repeated frame, re-sending the previous response"
                );
                match self.last_resp.clone() {
                    Some(f) => {
                        self.write(&f).await;
                    }
                    None => {
                        self.send_link_ack(shared).await;
                    }
                }
                return out;
            }
            self.fcb_expected = !self.fcb_expected;
        }

        match ctrl.fun {
            prim_fc::RESET_LINK => {
                tracing::debug!("link reset requested");
                self.link_event(
                    Kind::CtrlLinkReset,
                    Action::Observed,
                    "primary requested a link reset",
                    Some(addr),
                );
                // The first FCV frame after a reset carries FCB = 1.
                self.fcb_expected = true;
                self.last_resp = None;
                self.send_link_ack(shared).await;
                out.link_became_active = true;
            }
            prim_fc::RESET_USER | prim_fc::TEST_LINK => {
                self.send_link_ack(shared).await;
            }
            prim_fc::USER_DATA_CONF if self.busy => {
                // Refuse the data and leave the FCB where it was, so that the
                // primary's repetition of this frame is taken as new.
                self.fcb_expected = !self.fcb_expected;
                tracing::warn!("handlers are busy, answering user data with NACK");
                let f = self.sec_frame(sec_fc::CONF_NACK, shared.class1_pending());
                self.write(&f).await;
            }
            prim_fc::USER_DATA_CONF => {
                out.asdu = frame.asdu().map(|a| a.to_vec());
                self.send_link_ack(shared).await;
            }
            prim_fc::USER_DATA_NO_CONF => {
                // Unconfirmed data gets no link-layer response.
                out.asdu = frame.asdu().map(|a| a.to_vec());
            }
            prim_fc::REQ_ACCESS | prim_fc::REQ_STATUS => {
                self.send_link_status(shared).await;
            }
            prim_fc::REQ_DATA1 => {
                self.respond_class_data(1, shared).await;
            }
            prim_fc::REQ_DATA2 => {
                self.respond_class_data(2, shared).await;
            }
            _ => {
                tracing::warn!(%ctrl, "unhandled primary function code");
                self.link_event(
                    Kind::ProtoCs101Function,
                    Action::Rejected,
                    "unsupported primary link function",
                    Some(addr),
                );
                let f = self.sec_frame(sec_fc::RESP_LINK_NI, false);
                self.send_resp(f).await;
            }
        }
        out
    }

    // -- balanced mode primary role ---------------------------------------

    /// Complete this station's outstanding primary-role transaction.
    fn prim_confirm(&mut self, positive: bool) {
        if self.prim_out.is_none() {
            tracing::warn!("confirmation received with no primary frame outstanding");
            return;
        }
        if positive {
            if self.prim_out_ctrl.fcv {
                self.prim_fcb = !self.prim_out_ctrl.fcb;
            }
            if self.prim_out_ctrl.fun == prim_fc::RESET_LINK {
                tracing::debug!("primary role: link reset confirmed, transmit direction active");
                self.prim_active = true;
                self.prim_fcb = true;
            }
        }
        self.prim_out = None;
        self.prim_retry = 0;
        self.prim_deadline = None;
    }

    /// Handle a response from the peer to this station's primary role.
    fn handle_peer_secondary_frame(&mut self, ctrl: ControlField, cfg: &Config) {
        match ctrl.fun {
            sec_fc::CONF_ACK | sec_fc::RESP_STATUS => self.prim_confirm(true),
            // Link busy: keep the frame outstanding, the deadline retries it.
            sec_fc::CONF_NACK => tracing::warn!("the peer reports the link busy"),
            sec_fc::RESP_LINK_NF | sec_fc::RESP_LINK_NI => {
                tracing::warn!(fc = ctrl.fun, "the peer's link service is not available");
                self.prim_out = None;
                self.prim_retry = 0;
                self.prim_deadline = None;
                self.prim_active = false;
                self.prim_next_init = Instant::now() + cfg.timeout_response_t1;
            }
            _ => tracing::warn!(%ctrl, "unhandled secondary frame from the peer"),
        }
    }

    async fn prim_send_confirmed(&mut self, frame: Frame, cfg: &Config) {
        let ctrl = frame.control().expect("a fixed or variable frame");
        if !self.write(&frame).await {
            return;
        }
        self.prim_out = Some(frame);
        self.prim_out_ctrl = ctrl;
        self.prim_retry = 0;
        self.prim_deadline = Some(Instant::now() + cfg.timeout_response_t1);
    }

    /// Supervise the balanced-mode primary role: initialization, response
    /// timeouts with the configured repetitions, and transmission of queued
    /// data.
    async fn prim_tick(&mut self, shared: &Shared, cfg: &Config) {
        let now = Instant::now();

        if self.prim_out.is_some() {
            if self.prim_deadline.is_some_and(|d| now >= d) {
                if self.prim_retry < u32::from(cfg.max_repetitions) {
                    self.prim_retry += 1;
                    tracing::warn!("primary role: response timeout, repeating the frame");
                    if let Some(f) = self.prim_out.clone() {
                        self.write(&f).await;
                    }
                    self.prim_deadline = Some(now + cfg.timeout_repeat_t2);
                } else {
                    tracing::error!("primary role: response timeout after the repetitions");
                    self.prim_out = None;
                    self.prim_retry = 0;
                    self.prim_deadline = None;
                    self.prim_active = false;
                    self.prim_next_init = now + cfg.timeout_response_t1;
                }
            }
            return;
        }

        if !self.prim_active {
            if now >= self.prim_next_init {
                tracing::debug!("primary role: resetting the link to open the transmit direction");
                // Back off before trying again, so a dead peer is not hammered.
                self.prim_next_init = now + 2 * cfg.timeout_response_t1;
                let f = Frame::Fixed {
                    control: ControlField::primary(prim_fc::RESET_LINK, false, false, false),
                    link_addr: self.link_addr,
                };
                self.prim_send_confirmed(f, cfg).await;
            }
            return;
        }

        let Some(next) = shared.prim_queue.lock().unwrap().pop_front() else {
            return;
        };
        let raw = match next.marshal_binary() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(error = %e, "dropping an ASDU that cannot be encoded");
                return;
            }
        };
        tracing::debug!(asdu = %next, fcb = self.prim_fcb, "primary role: sending user data");
        let f = Frame::Variable {
            control: ControlField::primary(prim_fc::USER_DATA_CONF, true, self.prim_fcb, false),
            link_addr: self.link_addr,
            asdu: raw,
        };
        self.prim_send_confirmed(f, cfg).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asdu::PARAMS_STANDARD_101;
    use crate::cs101::frame::{SINGLE_CHAR_ACK, START_FIXED};

    fn shared() -> Shared {
        Shared {
            params: PARAMS_STANDARD_101,
            max_queue: 16,
            balanced: false,
            connected: AtomicBool::new(true),
            link_active: AtomicBool::new(false),
            class1: Mutex::new(VecDeque::new()),
            class2: Mutex::new(VecDeque::new()),
            prim_queue: Mutex::new(VecDeque::new()),
            active_notify: Notify::new(),
        }
    }

    /// A secondary at link address 1 with a one octet address, plus the
    /// receiver its outbound frames land in.
    fn secondary() -> (SecondaryState, Config, mpsc::Receiver<Vec<u8>>) {
        let cfg = Config {
            link_address: 1,
            link_addr_size: 1,
            ..Config::default()
        };
        let (tx, rx) = mpsc::channel(16);
        (SecondaryState::new(&cfg, tx), cfg, rx)
    }

    fn primary_frame(fun: u8, fcv: bool, fcb: bool, addr: u16, asdu: Vec<u8>) -> Frame {
        let control = ControlField::primary(fun, fcv, fcb, false);
        if asdu.is_empty() {
            Frame::Fixed {
                control,
                link_addr: addr,
            }
        } else {
            Frame::Variable {
                control,
                link_addr: addr,
                asdu,
            }
        }
    }

    // A frame sent to the broadcast address reaches every station on the line.
    // If they all answered, the replies would collide, so IEC 60870-5-2
    // subclass 5.1.1 only defines SEND/NO REPLY there.

    #[tokio::test]
    async fn a_busy_station_refuses_user_data_and_takes_the_repetition() {
        let (mut sec, cfg, mut rx) = secondary();
        let sh = shared();
        sec.busy = true;
        let f = primary_frame(prim_fc::USER_DATA_CONF, true, true, 1, vec![1, 2, 3]);

        assert_eq!(sec.handle_frame(&f, &sh, &cfg).await.asdu, None);
        let raw = rx.try_recv().unwrap();
        assert_eq!(ControlField::parse(raw[1]).fun, sec_fc::CONF_NACK);

        sec.busy = false;
        let out = sec.handle_frame(&f, &sh, &cfg).await;
        assert_eq!(out.asdu, Some(vec![1, 2, 3]), "not mistaken for a repeat");
    }

    #[tokio::test]
    async fn a_broadcast_of_unconfirmed_user_data_is_delivered_but_not_answered() {
        let (mut sec, cfg, mut rx) = secondary();
        let sh = shared();
        let f = primary_frame(
            prim_fc::USER_DATA_NO_CONF,
            false,
            false,
            0xff,
            vec![1, 2, 3],
        );

        let out = sec.handle_frame(&f, &sh, &cfg).await;
        assert_eq!(out.asdu, Some(vec![1, 2, 3]), "the ASDU is still delivered");
        assert!(
            rx.try_recv().is_err(),
            "but nothing may go back on the line"
        );
    }

    #[tokio::test]
    async fn a_confirmed_broadcast_is_dropped_rather_than_answered() {
        for fun in [
            prim_fc::RESET_LINK,
            prim_fc::REQ_STATUS,
            prim_fc::REQ_DATA1,
            prim_fc::REQ_DATA2,
            prim_fc::USER_DATA_CONF,
        ] {
            let (mut sec, cfg, mut rx) = secondary();
            let sh = shared();
            let f = primary_frame(fun, false, false, 0xff, Vec::new());

            let out = sec.handle_frame(&f, &sh, &cfg).await;
            assert!(!out.link_became_active, "fc {fun}");
            assert!(rx.try_recv().is_err(), "fc {fun} must not be answered");
        }
    }

    #[tokio::test]
    async fn a_broadcast_does_not_disturb_the_expected_frame_count_bit() {
        let (mut sec, cfg, _rx) = secondary();
        let sh = shared();
        let before = sec.fcb_expected;
        // A broadcast that wrongly sets FCV must not move the station's FCB
        // tracking, or the next real frame from the primary looks like a
        // repeat and gets answered from the cache instead of acted on.
        let f = primary_frame(prim_fc::USER_DATA_CONF, true, !before, 0xff, vec![9]);
        sec.handle_frame(&f, &sh, &cfg).await;
        assert_eq!(sec.fcb_expected, before);
    }

    #[tokio::test]
    async fn a_frame_addressed_to_this_station_is_still_answered() {
        // The guard above must not swallow ordinary traffic.
        let (mut sec, cfg, mut rx) = secondary();
        let sh = shared();
        let f = primary_frame(prim_fc::RESET_LINK, false, false, 1, Vec::new());

        let out = sec.handle_frame(&f, &sh, &cfg).await;
        assert!(out.link_became_active);
        assert!(rx.try_recv().is_ok(), "a directed reset is confirmed");
    }

    #[tokio::test]
    async fn a_frame_whose_fcv_contradicts_its_function_is_ignored() {
        // IEC 60870-5-2, table 1. Each of these would otherwise move the frame
        // count bit and make the next genuine frame look like a repeat.
        for (fun, fcv) in [
            (prim_fc::RESET_LINK, true),
            (prim_fc::REQ_STATUS, true),
            (prim_fc::REQ_DATA2, false),
            (prim_fc::REQ_DATA1, false),
            (prim_fc::USER_DATA_CONF, false),
        ] {
            let (mut sec, cfg, mut rx) = secondary();
            let sh = shared();
            let before = sec.fcb_expected;
            let f = primary_frame(fun, fcv, !before, 1, Vec::new());

            let out = sec.handle_frame(&f, &sh, &cfg).await;
            assert!(!out.link_became_active, "fc {fun}");
            assert!(
                rx.try_recv().is_err(),
                "fc {fun} with FCV={fcv} was answered"
            );
            assert_eq!(sec.fcb_expected, before, "fc {fun} moved the FCB");
        }
    }

    fn e5_secondary() -> (SecondaryState, Config, mpsc::Receiver<Vec<u8>>) {
        let cfg = Config {
            link_address: 1,
            link_addr_size: 1,
            use_single_char_ack: true,
            ..Config::default()
        };
        let (tx, rx) = mpsc::channel(16);
        (SecondaryState::new(&cfg, tx), cfg, rx)
    }

    #[tokio::test]
    async fn a_positive_acknowledgement_may_be_the_single_character() {
        let (mut sec, cfg, mut rx) = e5_secondary();
        let sh = shared();
        let f = primary_frame(prim_fc::RESET_LINK, false, false, 1, Vec::new());
        sec.handle_frame(&f, &sh, &cfg).await;
        assert_eq!(rx.try_recv().unwrap(), vec![SINGLE_CHAR_ACK]);
    }

    #[tokio::test]
    async fn no_data_may_be_answered_with_the_single_character() {
        let (mut sec, cfg, mut rx) = e5_secondary();
        let sh = shared();
        let f = primary_frame(prim_fc::REQ_DATA2, true, true, 1, Vec::new());
        sec.handle_frame(&f, &sh, &cfg).await;
        assert_eq!(rx.try_recv().unwrap(), vec![SINGLE_CHAR_ACK]);
    }

    #[tokio::test]
    async fn the_single_character_is_not_used_when_class_1_data_waits() {
        // E5 has no control field to carry ACD; answering with it would hide
        // the waiting events from the primary.
        let (mut sec, cfg, mut rx) = e5_secondary();
        let sh = shared();
        sh.class1
            .lock()
            .unwrap()
            .push_back(crate::asdu::Asdu::new_empty(PARAMS_STANDARD_101));
        let f = primary_frame(prim_fc::RESET_LINK, false, false, 1, Vec::new());
        sec.handle_frame(&f, &sh, &cfg).await;
        let raw = rx.try_recv().unwrap();
        assert_eq!(raw[0], START_FIXED, "a fixed frame, so ACD can be carried");
        assert!(ControlField::parse(raw[1]).acd);
    }

    #[tokio::test]
    async fn without_the_option_acknowledgements_are_fixed_frames() {
        let (mut sec, cfg, mut rx) = secondary();
        let sh = shared();
        let f = primary_frame(prim_fc::RESET_LINK, false, false, 1, Vec::new());
        sec.handle_frame(&f, &sh, &cfg).await;
        assert_eq!(rx.try_recv().unwrap()[0], START_FIXED);
    }
}
