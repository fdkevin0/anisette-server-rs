//! State-machine tests with a fake backend; these do not validate Apple provisioning or OTPs.
use anisette::{
    protocol::{EndMessage, HeadersRequest, Identifier, MAX_MESSAGE_BYTES},
    session::{ProvisioningContext, Session},
};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};

#[derive(Default)]
struct Calls {
    start: usize,
    finish: usize,
    routing: Option<u64>,
    cancel: usize,
    drop: usize,
}
type Reply = Result<&'static [u8], &'static str>;
const CPIM: Reply = Ok(b"c");
const STATE: Reply = Ok(&[0, 255]);
struct Fake {
    calls: Rc<RefCell<Calls>>,
    cpim: Reply,
    state: Reply,
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.calls.borrow_mut().drop += 1;
    }
}
impl ProvisioningContext for Fake {
    type Error = &'static str;
    fn start(&mut self, spim: &[u8]) -> Result<Vec<u8>, Self::Error> {
        assert_eq!(spim, b"s");
        self.calls.borrow_mut().start += 1;
        self.cpim.map(<[u8]>::to_vec)
    }
    fn finish(
        &mut self,
        ptm: &[u8],
        tk: &[u8],
        routing: Option<u64>,
    ) -> Result<Vec<u8>, Self::Error> {
        assert_eq!((ptm, tk), (&b"p"[..], &b"t"[..]));
        let mut calls = self.calls.borrow_mut();
        calls.finish += 1;
        calls.routing = routing;
        self.state.map(<[u8]>::to_vec)
    }
    fn cancel(&mut self) {
        self.calls.borrow_mut().cancel += 1;
    }
}
fn send(s: &mut Session<Fake>, message: Value) -> Value {
    s.receive::<_, ()>(&serde_json::to_vec(&message).unwrap(), |_| {
        panic!("unexpected create")
    })
    .unwrap()
}
fn begin(s: &mut Session<Fake>, calls: &Rc<RefCell<Calls>>, cpim: Reply, state: Reply) {
    let backend = Fake {
        calls: calls.clone(),
        cpim,
        state,
    };
    let message = br#"{"identifier":"ABEiM0RVZneImaq7zN3u/w=="}"#;
    assert_eq!(
        s.receive::<_, ()>(message, |_| Ok(backend)).unwrap(),
        json!({"result":"GiveStartProvisioningData"})
    );
}
fn start(s: &mut Session<Fake>) -> Value {
    send(s, json!({"spim":"cw=="}))
}
#[test]
fn handshake_is_ordered_and_success_drops_without_cancel() {
    let calls = Rc::default();
    let mut s = Session::default();
    assert_eq!(
        Session::<Fake>::initial_message(),
        json!({"result":"GiveIdentifier"})
    );
    begin(&mut s, &calls, CPIM, STATE);
    assert_eq!(
        start(&mut s),
        json!({"result":"GiveEndProvisioningData","cpim":"Yw=="})
    );
    assert_eq!(
        send(&mut s, json!({"ptm":"cA==","tk":"dA=="})),
        json!({"result":"ProvisioningSuccess","adi_pb":"AP8="})
    );
    assert!(s.is_closed());
    assert!(
        s.receive(b"{}", |_| -> Result<Fake, ()> {
            panic!("must not create twice")
        })
        .is_none()
    );
    assert!(s.timeout().is_none());
    drop(s);
    let c = calls.borrow();
    assert_eq!((c.start, c.finish, c.cancel, c.drop), (1, 1, 0, 1));
    assert_eq!(c.routing, None);
}

#[test]
fn hex_identifier_is_consistent_across_provisioning_and_headers() {
    let hex = "00112233445566778899aabbccddeeff";
    let expected = Identifier::decode("ABEiM0RVZneImaq7zN3u/w==").unwrap();
    let mut session = Session::new();
    let message = serde_json::to_vec(&json!({"identifier": hex})).unwrap();
    let reply = session.receive::<_, ()>(&message, |id| {
        assert_eq!(id, expected);
        Ok(Fake {
            calls: Rc::default(),
            cpim: CPIM,
            state: STATE,
        })
    });
    assert_eq!(reply, Some(json!({"result":"GiveStartProvisioningData"})));
    start(&mut session);
    let finish = send(&mut session, json!({"ptm":"cA==","tk":"dA=="}));
    let request: HeadersRequest = serde_json::from_value(json!({
        "identifier": hex,
        "adi_pb": finish["adi_pb"],
    }))
    .unwrap();
    assert_eq!(request.decode().unwrap(), (expected, vec![0, 255]));
}

#[test]
fn extended_finish_forwards_the_clients_exact_routing_value() {
    let calls = Rc::default();
    let mut session = Session::default();
    begin(&mut session, &calls, CPIM, STATE);
    start(&mut session);
    let end = json!({"ptm":"cA==", "tk":"dA==", "X-Apple-I-MD-RINFO":"9876543210"});
    let reply = send(&mut session, end);
    assert_eq!(reply["result"], "ProvisioningSuccess");
    assert_eq!(calls.borrow().routing, Some(9_876_543_210));
}
#[test]
fn disconnect_and_timeout_release_each_stage() {
    fn check(close: impl Fn(Session<Fake>)) {
        close(Session::default());
        let calls = Rc::default();
        let mut s = Session::default();
        begin(&mut s, &calls, CPIM, STATE);
        close(s);
        assert_eq!((calls.borrow().cancel, calls.borrow().drop), (0, 1));

        let mut s = Session::default();
        begin(&mut s, &calls, CPIM, STATE);
        start(&mut s);
        close(s);
        assert_eq!((calls.borrow().cancel, calls.borrow().drop), (1, 2));
    }
    check(drop);
    check(|mut s| assert_eq!(s.timeout(), Some(json!({"result":"Timeout"}))));
}
#[test]
fn wrong_sequence_fails_without_backend_calls() {
    let calls = Rc::default();
    let mut s = Session::default();
    assert_eq!(
        send(&mut s, json!({"spim":"cw=="})),
        json!({"result":"InvalidIdentifier"})
    );
    assert!(s.is_closed());
    let mut s = Session::default();
    begin(&mut s, &calls, CPIM, STATE);
    assert_eq!(
        send(&mut s, json!({"ptm":"cA==","tk":"dA=="}))["result"],
        "StartProvisioningError"
    );
    assert_eq!(calls.borrow().start, 0);
}
#[test]
fn invalid_end_cancels_including_missing_and_malformed_fields() {
    fn reject(message: Value) {
        let calls = Rc::default();
        let mut s = Session::default();
        begin(&mut s, &calls, CPIM, STATE);
        start(&mut s);
        assert_eq!(send(&mut s, message)["result"], "EndProvisioningError");
        drop(s);
        let c = calls.borrow();
        assert_eq!((c.finish, c.cancel, c.drop), (0, 1, 1));
    }
    reject(json!({}));
    reject(json!({"ptm":"cA==","tk":"!"}));
    reject(json!({"ptm":5,"tk":"dA=="}));
    reject(json!({"ptm":"cA==","tk":"dA==","X-Apple-I-MD-RINFO":0}));
    reject(json!({"ptm":"cA==","tk":"dA==","X-Apple-I-MD-RINFO":"-1"}));
}

#[test]
fn routing_extension_is_optional_but_strict_when_present() {
    let base = json!({"ptm":"cA==","tk":"dA=="});
    assert_eq!(
        serde_json::from_value::<EndMessage>(base.clone())
            .unwrap()
            .routing,
        None
    );
    let parse = |value| {
        let mut message = base.clone();
        message["X-Apple-I-MD-RINFO"] = value;
        serde_json::from_value::<EndMessage>(message).map(|m| m.routing)
    };
    assert_eq!(parse(json!(1)).unwrap(), Some(1));
    assert_eq!(parse(json!(u64::MAX)).unwrap(), Some(u64::MAX));
    assert_eq!(parse(json!("123456789")).unwrap(), Some(123456789));
    assert_eq!(
        parse(json!("18446744073709551615")).unwrap(),
        Some(u64::MAX)
    );
    assert!(parse(json!(0)).is_err());
    assert!(parse(json!(-1)).is_err());
    assert!(parse(json!(null)).is_err());
    assert!(parse(json!(1.5)).is_err());
    assert!(parse(json!("+1")).is_err());
    assert!(parse(json!(" 1")).is_err());
    assert!(parse(json!("18446744073709551616")).is_err());
    assert!(parse(json!("")).is_err());
}
#[test]
fn backend_errors_are_redacted_and_cleanup_is_exactly_once() {
    fn start_error(cpim: Reply, cancellations: usize) {
        let calls = Rc::default();
        let mut s = Session::default();
        begin(&mut s, &calls, cpim, STATE);
        let reply = start(&mut s);
        assert_eq!(reply["result"], "StartProvisioningError");
        assert!(!reply.to_string().contains("SECRET"));
        assert!(s.is_closed());
        drop(s);
        let c = calls.borrow();
        assert_eq!(
            (c.start, c.finish, c.cancel, c.drop),
            (1, 0, cancellations, 1)
        );
    }
    fn finish_error(state: Reply, cancellations: usize) {
        let calls = Rc::default();
        let mut s = Session::default();
        begin(&mut s, &calls, CPIM, state);
        start(&mut s);
        let reply = send(&mut s, json!({"ptm":"cA==","tk":"dA=="}));
        assert_eq!(reply["result"], "EndProvisioningError");
        assert!(!reply.to_string().contains("SECRET"));
        assert!(s.is_closed());
        drop(s);
        let c = calls.borrow();
        assert_eq!(
            (c.start, c.finish, c.cancel, c.drop),
            (1, 1, cancellations, 1)
        );
    }
    start_error(Err("SECRET"), 0);
    start_error(Ok(&[]), 1);
    finish_error(Err("SECRET"), 1);
    finish_error(Ok(&[]), 0);
}
#[test]
fn oversized_message_terminates_pending_session() {
    let calls = Rc::default();
    let mut s = Session::default();
    begin(&mut s, &calls, CPIM, STATE);
    start(&mut s);
    let reply = s
        .receive(
            &vec![b' '; MAX_MESSAGE_BYTES + 1],
            |_| -> Result<Fake, ()> { panic!() },
        )
        .unwrap();
    assert_eq!(reply["result"], "EndProvisioningError");
    assert_eq!(calls.borrow().cancel, 1);
}
#[test]
fn backend_init_failure_and_oversized_outputs_are_rejected() {
    let mut s = Session::<Fake>::default();
    let message = br#"{"identifier":"ABEiM0RVZneImaq7zN3u/w=="}"#;
    let reply = s.receive(message, |_| Err("SECRET_INIT")).unwrap();
    assert_eq!(reply["result"], "StartProvisioningError");
    assert!(!reply.to_string().contains("SECRET_INIT"));
    assert!(s.is_closed());

    static OVERSIZED: [u8; anisette::protocol::MAX_STATE_BYTES + 1] =
        [0; anisette::protocol::MAX_STATE_BYTES + 1];
    let calls = Rc::default();
    let mut s = Session::default();
    begin(&mut s, &calls, Ok(&OVERSIZED), STATE);
    assert_eq!(start(&mut s)["result"], "StartProvisioningError");
    assert_eq!(calls.borrow().cancel, 1);

    let calls = Rc::default();
    let mut s = Session::default();
    begin(&mut s, &calls, CPIM, Ok(&OVERSIZED));
    start(&mut s);
    assert_eq!(
        send(&mut s, json!({"ptm":"cA==","tk":"dA=="}))["result"],
        "EndProvisioningError"
    );
    assert_eq!(calls.borrow().cancel, 0);
}
