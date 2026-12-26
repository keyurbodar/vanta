use bytes::BytesMut;
use proptest::collection::{btree_map, vec};
use proptest::option;
use proptest::prelude::*;
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};
use vanta_cdp_wire::cdp::encode_attach_to_target_into;
use vanta_cdp_wire::{
    BidiCommand, BidiError, BidiEvent, BidiMessage, BidiResponse, CdpError, CdpEvent, CdpMessage,
    CdpRequest, CdpResponse, WebDriverError, WebDriverResponse,
};

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<String>().prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            vec(inner.clone(), 0..4).prop_map(Value::from),
            btree_map(any::<String>(), inner, 0..4).prop_map(|m| json!(m)),
        ]
    })
}

fn object() -> impl Strategy<Value = Value> {
    btree_map(any::<String>(), json_value(), 0..4).prop_map(|m| json!(m))
}

fn raw(value: &Value) -> Box<RawValue> {
    to_raw_value(value).expect("serializable")
}

fn parse(buf: &BytesMut) -> Value {
    serde_json::from_slice(buf).expect("encoder emits valid JSON")
}

fn fields<const N: usize>(entries: [(&str, Option<Value>); N]) -> Value {
    entries
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn recode_cdp(buf: &BytesMut) -> BytesMut {
    let mut again = BytesMut::new();
    match CdpMessage::decode(buf).expect("decodable") {
        CdpMessage::Request(m) => m.encode_request_into(&mut again),
        CdpMessage::Response(m) => m.encode_response_into(&mut again),
        CdpMessage::Event(m) => m.encode_event_into(&mut again),
    }
    again
}

proptest! {
    #[test]
    fn cdp_request(id: i64, method: String, params in option::of(object()), session: Option<String>) {
        let params_raw = params.as_ref().map(raw);
        let mut buf = BytesMut::new();
        CdpRequest {
            id,
            method: method.as_str().into(),
            params: params_raw.as_deref(),
            session_id: session.as_deref().map(Into::into),
        }
        .encode_request_into(&mut buf);
        prop_assert_eq!(parse(&buf), fields([
            ("id", Some(json!(id))),
            ("method", Some(json!(method))),
            ("params", params),
            ("sessionId", session.map(Value::from)),
        ]));
        prop_assert!(matches!(CdpMessage::decode(&buf), Ok(CdpMessage::Request(_))));
        prop_assert_eq!(recode_cdp(&buf), buf);
    }

    #[test]
    fn cdp_response(id: i64, result in object(), session: Option<String>) {
        let result_raw = raw(&result);
        let mut buf = BytesMut::new();
        CdpResponse { id, outcome: Ok(&result_raw), session_id: session.as_deref().map(Into::into) }
            .encode_response_into(&mut buf);
        prop_assert_eq!(parse(&buf), fields([
            ("id", Some(json!(id))),
            ("result", Some(result)),
            ("sessionId", session.map(Value::from)),
        ]));
        prop_assert_eq!(recode_cdp(&buf), buf);
    }

    #[test]
    fn cdp_error(id: i64, code: i64, message: String, data in option::of(object())) {
        let data_raw = data.as_ref().map(raw);
        let error = CdpError { code, message: message.as_str().into(), data: data_raw.as_deref() };
        let mut buf = BytesMut::new();
        CdpResponse { id, outcome: Err(error), session_id: None }.encode_response_into(&mut buf);
        let error = fields([
            ("code", Some(json!(code))),
            ("message", Some(json!(message))),
            ("data", data),
        ]);
        prop_assert_eq!(parse(&buf), json!({"id": id, "error": error}));
        prop_assert_eq!(recode_cdp(&buf), buf);
    }

    #[test]
    fn cdp_event(method: String, params in option::of(object()), session: Option<String>) {
        let params_raw = params.as_ref().map(raw);
        let mut buf = BytesMut::new();
        CdpEvent {
            method: method.as_str().into(),
            params: params_raw.as_deref(),
            session_id: session.as_deref().map(Into::into),
        }
        .encode_event_into(&mut buf);
        prop_assert_eq!(parse(&buf), fields([
            ("method", Some(json!(method))),
            ("params", params),
            ("sessionId", session.map(Value::from)),
        ]));
        prop_assert_eq!(recode_cdp(&buf), buf);
    }

    #[test]
    fn cdp_attach_is_valid_json(id: i64, target: String, session: String) {
        let mut buf = BytesMut::new();
        encode_attach_to_target_into(&mut buf, id, Some(&session), &target);
        prop_assert_eq!(parse(&buf), json!({
            "id": id,
            "method": "Target.attachToTarget",
            "params": {"targetId": target, "flatten": true},
            "sessionId": session,
        }));
    }

    #[test]
    fn decoders_never_panic(frame in vec(any::<u8>(), 0..64), status: u16) {
        let _ = CdpMessage::decode(&frame);
        let _ = BidiCommand::decode(&frame);
        let _ = BidiMessage::decode(&frame);
        let _ = WebDriverResponse::decode(status, &frame);
    }

    #[test]
    fn bidi_command(id in 0..=vanta_cdp_wire::bidi::MAX_COMMAND_ID, method: String, params in object()) {
        let params_raw = raw(&params);
        let mut buf = BytesMut::new();
        BidiCommand { id, method: method.as_str().into(), params: &params_raw }
            .encode_command_into(&mut buf);
        prop_assert_eq!(parse(&buf), json!({"id": id, "method": method, "params": params}));
        let mut again = BytesMut::new();
        BidiCommand::decode(&buf).expect("decodable").encode_command_into(&mut again);
        prop_assert_eq!(again, buf);
    }

    #[test]
    fn bidi_message(
        id in 0..=vanta_cdp_wire::bidi::MAX_COMMAND_ID,
        text: [String; 3],
        payload in object(),
        has_id: bool,
    ) {
        let payload_raw = raw(&payload);
        let [a, b, c] = &text;
        let error_id = has_id.then_some(id);
        for (message, expected) in [
            (
                BidiMessage::Success(BidiResponse { id, result: &payload_raw }),
                json!({"type": "success", "id": id, "result": payload}),
            ),
            (
                BidiMessage::Event(BidiEvent { method: a.into(), params: &payload_raw }),
                json!({"type": "event", "method": a, "params": payload}),
            ),
            (
                BidiMessage::Error(BidiError {
                    id: error_id,
                    error: a.into(),
                    message: b.into(),
                    stacktrace: Some(c.into()),
                }),
                json!({"type": "error", "id": error_id, "error": a, "message": b, "stacktrace": c}),
            ),
        ] {
            let mut buf = BytesMut::new();
            message.encode_message_into(&mut buf);
            prop_assert_eq!(parse(&buf), expected);
            let mut again = BytesMut::new();
            BidiMessage::decode(&buf).expect("decodable").encode_message_into(&mut again);
            prop_assert_eq!(again, buf);
        }
    }

    #[test]
    fn webdriver_response(text: [String; 3], value in json_value()) {
        let value_raw = raw(&value);
        let [error, message, stacktrace] = &text;
        for (response, expected) in [
            (WebDriverResponse::Success(&value_raw), json!({"value": value})),
            (
                WebDriverResponse::Error(WebDriverError {
                    error: error.into(),
                    message: message.into(),
                    stacktrace: stacktrace.into(),
                    data: None,
                }),
                json!({"value": {"error": error, "message": message, "stacktrace": stacktrace}}),
            ),
        ] {
            let mut buf = BytesMut::new();
            let status = response.encode_response_into(&mut buf);
            prop_assert_eq!(parse(&buf), expected);
            let mut again = BytesMut::new();
            let decoded = WebDriverResponse::decode(status, &buf).expect("decodable");
            prop_assert_eq!(decoded.encode_response_into(&mut again), status);
            prop_assert_eq!(again, buf);
        }
    }
}
