use super::*;

struct Relay;

#[async_trait::async_trait]
impl ServerHandler for Relay {
    async fn interrogation(&self, _: &dyn Device, _: u8) -> Result<Vec<TimeTaggedInfo>> {
        Ok(vec![TimeTaggedInfo {
            fun: fun::OVERCURRENT_PROTECTION,
            inf: inf::PROTECTION_ACTIVE,
            dpi: Dpi::On,
            ..Default::default()
        }])
    }
}

const ADDR: u16 = 3;

struct Bench {
    server: Arc<Server<Relay>>,
    link: LinkState,
    session: Session,
    requests: mpsc::Sender<Request>,
    received: mpsc::Receiver<Request>,
}

impl Bench {
    fn new(queue: usize) -> Bench {
        let server = Server::new(
            Relay,
            ServerConfig {
                transport: TransportType::TcpServer,
                tcp: TcpConfig {
                    address: "127.0.0.1:0".into(),
                    ..Default::default()
                },
                link_address: ADDR as u8,
                ..Default::default()
            },
        )
        .unwrap();
        server.connected.store(true, Ordering::Release);
        let session = Session::new(
            server.security.clone(),
            "iec103",
            "server",
            0,
            PeerInfo::default(),
        );
        let (requests, received) = mpsc::channel(queue);
        Bench {
            server,
            link: LinkState::default(),
            session,
            requests,
            received,
        }
    }

    fn send(&mut self, fun: u8, fcv: bool, fcb: bool, asdu: Option<Asdu>) -> Option<Frame> {
        let control = ControlField::primary(fun, fcv, fcb, false);
        let frame = match asdu {
            Some(a) => Frame::Variable {
                control,
                link_addr: ADDR,
                asdu: a.marshal_binary().unwrap(),
            },
            None => Frame::Fixed {
                control,
                link_addr: ADDR,
            },
        };
        let raw =
            self.server
                .handle_frame(&mut self.link, &self.session, &frame, &self.requests)?;
        Some(parse(&raw))
    }

    fn reset(&mut self) {
        self.send(prim_fc::RESET_LINK, false, false, None).unwrap();
    }

    /// The ASDU a class poll returns, if any.
    fn poll(&mut self, class: u8, fcb: bool) -> Option<Asdu> {
        let fun = if class == 1 {
            prim_fc::REQ_DATA1
        } else {
            prim_fc::REQ_DATA2
        };
        let frame = self.send(fun, true, fcb, None)?;
        frame.asdu().map(|raw| Asdu::unmarshal_binary(raw).unwrap())
    }

    async fn handle(&mut self) {
        let request = self.received.try_recv().expect("a request");
        self.server.handle_request(&self.session, request).await;
    }
}

/// Decode what the server sends, whose shape is fixed here.
fn parse(raw: &[u8]) -> Frame {
    let control = |b| ControlField::parse(b);
    match raw[0] {
        crate::cs101::START_FIXED => Frame::Fixed {
            control: control(raw[1]),
            link_addr: u16::from(raw[2]),
        },
        _ => Frame::Variable {
            control: control(raw[4]),
            link_addr: u16::from(raw[5]),
            asdu: raw[6..raw.len() - 2].to_vec(),
        },
    }
}

#[test]
fn both_resets_are_answered_with_an_identification() {
    for (fun, cause, information) in [
        (prim_fc::RESET_LINK, Cause::RESET_CU, inf::RESET_CU),
        (PRIM_FC_RESET_FCB, Cause::RESET_FCB, inf::RESET_FCB),
    ] {
        let mut b = Bench::new(4);
        let ack = b.send(fun, false, false, None).unwrap();
        assert!(ack.control().unwrap().acd);
        let id = b.poll(1, true).unwrap();
        assert_eq!((id.coa, id.inf()), (cause, information));
    }
}

#[test]
fn nothing_with_a_frame_count_bit_is_answered_before_a_reset() {
    let mut b = Bench::new(4);
    assert_eq!(b.send(prim_fc::REQ_DATA2, true, true, None), None);
    assert!(b.send(prim_fc::REQ_STATUS, false, false, None).is_some());
}

#[test]
fn a_repeated_poll_gets_the_same_answer() {
    let mut b = Bench::new(4);
    b.reset();
    let first = b.send(prim_fc::REQ_DATA1, true, true, None);
    assert_eq!(b.send(prim_fc::REQ_DATA1, true, true, None), first);
    assert_eq!(b.poll(1, false), None);
}

#[test]
fn class_2_holds_only_the_latest_measurands() {
    let mut b = Bench::new(4);
    b.reset();
    for v in [0.25, 0.5] {
        let info = MeasurandsInfo {
            fun: fun::OVERCURRENT_PROTECTION,
            inf: inf::MEASURAND_I,
            values: vec![crate::cs103::Measurand::from_f64(v)],
        };
        b.server
            .send_measurands(TypeId::MEASURANDS_I, &info)
            .unwrap();
    }
    assert_eq!(b.server.buffered(), (1, 1));
    let m = b.poll(2, true).unwrap().get_measurands().unwrap();
    assert_eq!(m.values[0].f64(), 0.5);
}

#[tokio::test]
async fn events_overtake_an_interrogation_and_a_reset_discards_it() {
    let mut b = Bench::new(4);
    b.reset();
    b.poll(1, true).unwrap(); // identification
    let gi = Asdu::general_interrogation(ADDR as u8, 9);
    b.send(prim_fc::USER_DATA_CONF, true, false, Some(gi.clone()));
    b.handle().await;
    b.server
        .send_event(Cause::SPONTANEOUS, &TimeTaggedInfo::default())
        .unwrap();

    assert_eq!(b.poll(1, true).unwrap().coa, Cause::SPONTANEOUS);
    assert_eq!(b.poll(1, false).unwrap().coa, Cause::GI);
    assert_eq!(b.poll(1, true).unwrap().get_gi_termination(), Ok(9));

    b.send(prim_fc::USER_DATA_CONF, true, false, Some(gi));
    b.handle().await;
    b.reset();
    assert_eq!(b.server.buffered(), (1, 0), "only the identification");
}

#[tokio::test]
async fn a_command_is_acknowledged_negatively_when_refused() {
    let mut b = Bench::new(4);
    b.reset();
    b.poll(1, true).unwrap();
    let cmd = Asdu::general_command(ADDR as u8, 160, 16, Dco::On, 7);
    b.send(prim_fc::USER_DATA_CONF, true, false, Some(cmd));
    b.handle().await;
    let ack = b.poll(1, true).unwrap();
    assert_eq!(ack.coa, Cause::COMMAND_ACK_NEG);
    assert_eq!(ack.get_time_tagged().unwrap().sin, 7);
}

#[tokio::test]
async fn busy_handlers_answer_nack_and_take_the_repetition() {
    let mut b = Bench::new(1);
    b.reset();
    let cmd = Asdu::general_command(ADDR as u8, 160, 16, Dco::On, 7);
    b.send(prim_fc::USER_DATA_CONF, true, true, Some(cmd.clone()));
    let nack = b
        .send(prim_fc::USER_DATA_CONF, true, false, Some(cmd.clone()))
        .unwrap();
    assert_eq!(nack.control().unwrap().fun, sec_fc::CONF_NACK);

    b.received.try_recv().unwrap();
    let ack = b
        .send(prim_fc::USER_DATA_CONF, true, false, Some(cmd))
        .unwrap();
    assert_eq!(ack.control().unwrap().fun, sec_fc::CONF_ACK);
    assert!(b.received.try_recv().is_ok());
}

#[test]
fn a_broadcast_is_never_answered() {
    let mut b = Bench::new(4);
    let frame = Frame::Fixed {
        control: ControlField::primary(prim_fc::RESET_LINK, false, false, false),
        link_addr: u16::from(GLOBAL_COMMON_ADDR),
    };
    let out = b
        .server
        .handle_frame(&mut b.link, &b.session, &frame, &b.requests);
    assert_eq!(out, None);
    assert!(!b.server.is_link_active());
}
