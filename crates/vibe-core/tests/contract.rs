//! Checks `vibe_core::rpc` against the shared contract in `protocol/`. The
//! Swift side runs the same checks (swift/VibeOS/Tests/VibeRPCTests), so a
//! change on either side that isn't made to the contract fails a test.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
use serde::{Serialize, forward_to_deserialize_any};
use serde_json::{Value, json};
use vibe_core::model::{
    Activity, AdminNeed, AgentKind, AgentState, Certainty, CheckId, CheckState, Environment,
    EventKind, GhState, HostLink, LoginTool, MessageRole, Mode, Model, PiTarget, ProjectSource,
    Reasoning, ServiceRole, ServiceState, SessionState, SignInState, SignInWhat, StopReason,
    ToolboxAction, ToolboxState, TunnelState, WakeupKind,
};
use vibe_core::paths;
use vibe_core::rpc::*;

fn protocol_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol")
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn index() -> Value {
    read_json(&protocol_dir().join("vibed-rpc.json"))
}

struct Example {
    name: String,
    /// `None` for a malformed `request_raw` line, or a notification example.
    request: Option<Value>,
    /// `Null` for none.
    response: Value,
    /// Notifications the daemon sends on the connection after the response.
    events: Vec<Value>,
    /// A notification example: a message the daemon sends unasked.
    notification: Option<Value>,
}

fn examples() -> Vec<Example> {
    let dir = protocol_dir().join("examples");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no examples in {}", dir.display());
    paths
        .iter()
        .map(|p| {
            let v = read_json(p);
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            let obj = v
                .as_object()
                .unwrap_or_else(|| panic!("{name}: not an object"));
            let mut keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            if keys == BTreeSet::from(["description", "notification"]) {
                return Example {
                    name,
                    request: None,
                    response: Value::Null,
                    events: vec![],
                    notification: Some(obj["notification"].clone()),
                };
            }
            let has_raw = keys.contains("request_raw");
            let has_events = keys.remove("events");
            assert!(
                keys == BTreeSet::from(["description", "request", "response"])
                    || keys == BTreeSet::from(["description", "request_raw", "response"]),
                "{name}: an example has `description`, `request` or `request_raw`, `response` \
                 and maybe `events`; or `description` and `notification`"
            );
            if has_raw {
                assert!(
                    obj["request_raw"].is_string(),
                    "{name}: request_raw is a string"
                );
            }
            let events = if has_events {
                let events = obj["events"].as_array().cloned().unwrap_or_default();
                assert!(!events.is_empty(), "{name}: `events` is a non-empty array");
                events
            } else {
                vec![]
            };
            Example {
                name,
                request: (!has_raw).then(|| obj["request"].clone()),
                response: obj["response"].clone(),
                events,
                notification: None,
            }
        })
        .collect()
}

/// Reads the field names serde uses for a struct, without a value.
fn fields_of<T: DeserializeOwned>() -> BTreeSet<&'static str> {
    struct Probe<'a>(&'a mut Option<&'static [&'static str]>);

    impl<'de> Deserializer<'de> for Probe<'_> {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("not a struct"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = Some(fields);
            Err(de::Error::custom("probed"))
        }

        forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
            byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
            enum identifier ignored_any
        }
    }

    let mut fields = None;
    let _ = T::deserialize(Probe(&mut fields));
    fields
        .expect("type deserializes as a struct")
        .iter()
        .copied()
        .collect()
}

/// The last segment of a type's path, as the index names types.
fn short_name<T>() -> &'static str {
    let full = std::any::type_name::<T>();
    full.rsplit("::").next().unwrap()
}

/// The serde field names of every type named in the index.
fn rust_types() -> BTreeMap<&'static str, BTreeSet<&'static str>> {
    fn entry<T: DeserializeOwned>() -> (&'static str, BTreeSet<&'static str>) {
        (short_name::<T>(), fields_of::<T>())
    }
    BTreeMap::from([
        entry::<Request>(),
        entry::<Response>(),
        entry::<ErrorObject>(),
        entry::<HelloParams>(),
        entry::<HelloResult>(),
        entry::<ProtocolMismatchData>(),
        entry::<NoParams>(),
        entry::<HostParams>(),
        entry::<HostInfo>(),
        entry::<MemoryUse>(),
        entry::<HostList>(),
        entry::<HostAddParams>(),
        entry::<HostNameParams>(),
        entry::<HostRemoveParams>(),
        entry::<TunnelPrepared>(),
        entry::<HostInstall>(),
        entry::<HostAdmin>(),
        entry::<SignInStartParams>(),
        entry::<SignInParams>(),
        entry::<SignInGetParams>(),
        entry::<SignInAnswerParams>(),
        entry::<SignIn>(),
        entry::<Project>(),
        entry::<ProjectList>(),
        entry::<ProjectAddParams>(),
        entry::<ProjectParams>(),
        entry::<ProjectRemoveParams>(),
        entry::<Profile>(),
        entry::<ProfileList>(),
        entry::<ProfileCreateParams>(),
        entry::<ProfileUpdateParams>(),
        entry::<ProfileParams>(),
        entry::<HostLimits>(),
        entry::<LimitsSetParams>(),
        entry::<McpSettings>(),
        entry::<McpSetParams>(),
        entry::<McpServe>(),
        entry::<McpServeSetParams>(),
        entry::<ApiKey>(),
        entry::<KeyList>(),
        entry::<KeyCreateParams>(),
        entry::<KeyCreated>(),
        entry::<KeyParams>(),
        entry::<KeyVerifyParams>(),
        entry::<KeyHash>(),
        entry::<KeySyncParams>(),
        entry::<GhStatusParams>(),
        entry::<GhStatus>(),
        entry::<Subscribed>(),
        entry::<Event>(),
        entry::<SessionParams>(),
        entry::<SessionList>(),
        entry::<SessionInfo>(),
        entry::<SessionExit>(),
        entry::<SessionAttach>(),
        entry::<AgentStartParams>(),
        entry::<AgentDeleteParams>(),
        entry::<AgentParams>(),
        entry::<Agent>(),
        entry::<AgentStatus>(),
        entry::<Wakeup>(),
        entry::<AgentList>(),
        entry::<AgentSendParams>(),
        entry::<AgentSent>(),
        entry::<AgentCheckParams>(),
        entry::<AgentCheck>(),
        entry::<AgentOutputParams>(),
        entry::<AgentOutput>(),
        entry::<AgentMessagesParams>(),
        entry::<Message>(),
        entry::<MessageList>(),
        entry::<ToolboxStatus>(),
        entry::<ToolboxRun>(),
        entry::<ToolboxLogins>(),
        entry::<Login>(),
        entry::<PiBinary>(),
        entry::<PiVms>(),
        entry::<PiStatus>(),
        entry::<PiInstallParams>(),
        entry::<PiForgetParams>(),
        entry::<PiOffered>(),
        entry::<PiModelsParams>(),
        entry::<PiModels>(),
        entry::<PiProvider>(),
        entry::<PiModel>(),
        entry::<AgentModelsParams>(),
        entry::<AgentModels>(),
        entry::<AgentModel>(),
        entry::<DoctorReport>(),
        entry::<DoctorCheck>(),
        entry::<DoctorFixParams>(),
        entry::<ServiceInfo>(),
        entry::<ServiceList>(),
        entry::<ServiceParams>(),
        entry::<ServiceAuthorization>(),
        entry::<ServiceCompleteParams>(),
        entry::<ServiceTokenParams>(),
        entry::<ServiceAccess>(),
        entry::<ServiceFollowParams>(),
        entry::<ServiceHost>(),
        entry::<ServiceOverview>(),
        entry::<ServiceOverviewList>(),
        entry::<ServiceSetParams>(),
        entry::<ServiceAuditEntry>(),
        entry::<ServiceAuditList>(),
    ])
}

/// A method's Rust types: their index names, and a check that decodes an
/// example's params and result into them.
struct MethodTypes {
    params: &'static str,
    result: &'static str,
    check: fn(&Value, &Value, &str),
}

fn method<M: Method>() -> (&'static str, MethodTypes) {
    fn check<M: Method>(params: &Value, result: &Value, what: &str) {
        round_trip::<M::Params>(
            params,
            short_name::<M::Params>(),
            &format!("{what}: params"),
        );
        round_trip::<M::Result>(
            result,
            short_name::<M::Result>(),
            &format!("{what}: result"),
        );
    }
    (
        M::NAME,
        MethodTypes {
            params: short_name::<M::Params>(),
            result: short_name::<M::Result>(),
            check: check::<M>,
        },
    )
}

/// Every method's types; `METHODS` must list exactly these.
fn rust_methods() -> BTreeMap<&'static str, MethodTypes> {
    BTreeMap::from([
        method::<Hello>(),
        method::<HostsList>(),
        method::<HostsAdd>(),
        method::<HostsUpgrade>(),
        method::<HostsAdmin>(),
        method::<SignInStart>(),
        method::<SignInGet>(),
        method::<SignInAnswer>(),
        method::<SignInCancel>(),
        method::<HostsRemove>(),
        method::<TunnelPrepare>(),
        method::<ProjectsList>(),
        method::<ProjectsAdd>(),
        method::<ProjectsRemove>(),
        method::<ProfilesList>(),
        method::<ProfilesCreate>(),
        method::<ProfilesUpdate>(),
        method::<ProfilesDelete>(),
        method::<LimitsGet>(),
        method::<LimitsSet>(),
        method::<McpGet>(),
        method::<McpSet>(),
        method::<McpServeGet>(),
        method::<McpServeSet>(),
        method::<KeysList>(),
        method::<KeysCreate>(),
        method::<KeysRevoke>(),
        method::<KeysVerify>(),
        method::<KeysSync>(),
        method::<GhStatusGet>(),
        method::<EventsSubscribe>(),
        method::<SessionsList>(),
        method::<SessionsAttach>(),
        method::<AgentsStart>(),
        method::<AgentsList>(),
        method::<AgentsDelete>(),
        method::<AgentsInterrupt>(),
        method::<AgentsSend>(),
        method::<AgentsCheck>(),
        method::<AgentsOutput>(),
        method::<AgentsMessages>(),
        method::<ToolboxStatusGet>(),
        method::<ToolboxOpen>(),
        method::<ToolboxUpdate>(),
        method::<ToolboxRebuild>(),
        method::<ToolboxLoginsGet>(),
        method::<ToolboxClose>(),
        method::<PiStatusGet>(),
        method::<PiModelsGet>(),
        method::<AgentModelsGet>(),
        method::<PiInstall>(),
        method::<PiForget>(),
        method::<DoctorCheckGet>(),
        method::<DoctorFix>(),
        method::<ServicesList>(),
        method::<ServicesConnect>(),
        method::<ServicesComplete>(),
        method::<ServicesToken>(),
        method::<ServicesFollow>(),
        method::<ServicesOverview>(),
        method::<ServicesDisconnect>(),
        method::<ServicesSet>(),
        method::<ServicesAudit>(),
    ])
}

/// The (params, result) type names of each method, as the index names them.
fn rust_method_types(method: &str) -> (&'static str, &'static str) {
    let methods = rust_methods();
    let m = methods
        .get(method)
        .unwrap_or_else(|| panic!("{method} has no Rust types; add it to rust_methods"));
    (m.params, m.result)
}

/// The variants of every enum the index lists.
fn rust_enums() -> BTreeMap<&'static str, Vec<&'static str>> {
    fn names<T: Copy>(all: &[T], name: fn(T) -> &'static str) -> Vec<&'static str> {
        all.iter().map(|v| name(*v)).collect()
    }
    BTreeMap::from([
        ("Environment", names(Environment::ALL, Environment::as_str)),
        ("AgentKind", names(AgentKind::ALL, AgentKind::as_str)),
        ("PiTarget", names(PiTarget::ALL, PiTarget::as_str)),
        ("Model", names(Model::ALL, Model::as_str)),
        ("Reasoning", names(Reasoning::ALL, Reasoning::as_str)),
        ("Mode", names(Mode::ALL, Mode::as_str)),
        (
            "ProjectSource",
            names(ProjectSource::ALL, ProjectSource::as_str),
        ),
        ("GhState", names(GhState::ALL, GhState::as_str)),
        ("EventKind", names(EventKind::ALL, EventKind::as_str)),
        ("HostLink", names(HostLink::ALL, HostLink::as_str)),
        ("TunnelState", names(TunnelState::ALL, TunnelState::as_str)),
        (
            "SessionState",
            names(SessionState::ALL, SessionState::as_str),
        ),
        ("AgentState", names(AgentState::ALL, AgentState::as_str)),
        ("Activity", names(Activity::ALL, Activity::as_str)),
        ("Certainty", names(Certainty::ALL, Certainty::as_str)),
        ("WakeupKind", names(WakeupKind::ALL, WakeupKind::as_str)),
        ("StopReason", names(StopReason::ALL, StopReason::as_str)),
        (
            "ToolboxState",
            names(ToolboxState::ALL, ToolboxState::as_str),
        ),
        (
            "ToolboxAction",
            names(ToolboxAction::ALL, ToolboxAction::as_str),
        ),
        ("LoginTool", names(LoginTool::ALL, LoginTool::as_str)),
        ("CheckId", names(CheckId::ALL, CheckId::as_str)),
        ("AdminNeed", names(AdminNeed::ALL, AdminNeed::as_str)),
        ("SignInWhat", names(SignInWhat::ALL, SignInWhat::as_str)),
        ("SignInState", names(SignInState::ALL, SignInState::as_str)),
        ("CheckState", names(CheckState::ALL, CheckState::as_str)),
        (
            "ServiceState",
            names(ServiceState::ALL, ServiceState::as_str),
        ),
        ("ServiceRole", names(ServiceRole::ALL, ServiceRole::as_str)),
        ("MessageRole", names(MessageRole::ALL, MessageRole::as_str)),
    ])
}

/// The type of an error code's `data`, if it has one.
fn rust_error_data(code: ErrorCode) -> Option<&'static str> {
    match code {
        ErrorCode::ProtocolMismatch => Some("ProtocolMismatchData"),
        _ => None,
    }
}

/// The fields of `ty` the index says may be absent. `None` for `Response`,
/// whose rule is exactly one of `result` and `error`.
fn optional_fields(ty: &str) -> Option<BTreeSet<String>> {
    index()["optional"].get(ty).map(|fields| {
        fields
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap().to_owned())
            .collect()
    })
}

/// Decodes `value` as `T` (named `ty` in the index), checks it re-encodes to
/// the same JSON, and that each field can be left out exactly when the index
/// says it's optional.
fn round_trip<T: DeserializeOwned + Serialize>(value: &Value, ty: &str, what: &str) {
    let typed: T = serde_json::from_value(value.clone())
        .unwrap_or_else(|e| panic!("{what} doesn't decode: {e}\n{value}"));
    assert_eq!(
        serde_json::to_value(&typed).unwrap(),
        *value,
        "{what} doesn't re-encode to the same JSON"
    );
    if let Some(optional) = optional_fields(ty) {
        for field in value.as_object().unwrap().keys() {
            let mut without = value.clone();
            without.as_object_mut().unwrap().remove(field);
            let decodes = serde_json::from_value::<T>(without).is_ok();
            assert_eq!(
                decodes,
                optional.contains(field),
                "{what}: {ty} without `{field}` should {}decode",
                if optional.contains(field) { "" } else { "not " }
            );
        }
    }
}

#[test]
fn index_matches_rust() {
    let index = index();
    assert_eq!(index["protocol_version"], PROTOCOL_VERSION);
    assert_eq!(index["jsonrpc"], "2.0");
    assert_eq!(index["max_message_bytes"], MAX_MESSAGE_BYTES);
    assert_eq!(index["socket"]["env"], paths::SOCKET_ENV);
    assert_eq!(index["socket"]["macos"], paths::MACOS_SOCKET);
    assert_eq!(index["socket"]["linux"], paths::LINUX_SOCKET);

    let methods = index["methods"].as_array().unwrap();
    let names: Vec<&str> = methods
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names, METHODS,
        "methods differ from vibe_core::rpc::METHODS"
    );
    for m in methods {
        let (params, result) = rust_method_types(m["name"].as_str().unwrap());
        assert_eq!(m["params"], params, "{}: params type", m["name"]);
        assert_eq!(m["result"], result, "{}: result type", m["name"]);
    }

    let notifications: Vec<&str> = index["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["name"].as_str().unwrap())
        .collect();
    assert_eq!(notifications, NOTIFICATIONS);
    assert_eq!(
        index["notifications"][0]["params"],
        short_name::<<EventNotice as Notification>::Params>()
    );

    let enums: BTreeMap<&str, Vec<&str>> = index["enums"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            let names = v
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap())
                .collect();
            (k.as_str(), names)
        })
        .collect();
    assert_eq!(enums, rust_enums(), "the index's enums differ from Rust's");

    let errors = index["errors"].as_array().unwrap();
    assert_eq!(errors.len(), ErrorCode::ALL.len(), "error codes differ");
    for (e, code) in errors.iter().zip(ErrorCode::ALL) {
        assert_eq!(e["name"], code.name());
        assert_eq!(e["code"], code.code(), "{}", code.name());
        assert_eq!(
            e.get("data").and_then(Value::as_str),
            rust_error_data(code),
            "{}",
            code.name()
        );
    }
}

#[test]
fn types_match_serde_fields() {
    let index = index();
    let declared = index["types"].as_object().unwrap();
    let rust = rust_types();
    assert_eq!(
        declared.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        rust.keys().copied().collect::<BTreeSet<_>>(),
        "the index's types differ from the Rust types"
    );
    for (name, fields) in declared {
        let list: Vec<&str> = fields
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        let set: BTreeSet<&str> = list.iter().copied().collect();
        assert_eq!(set.len(), list.len(), "{name} lists a field twice");
        assert_eq!(
            set,
            rust[name.as_str()],
            "{name}: fields differ from serde's"
        );
    }
    // Optional fields are declared for every type but Response, whose rule is
    // exactly one of `result` and `error`.
    let optional = index["optional"].as_object().unwrap();
    let mut expected: BTreeSet<&str> = declared.keys().map(String::as_str).collect();
    expected.remove("Response");
    assert_eq!(
        optional.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        expected
    );
    for (name, fields) in optional {
        for f in fields.as_array().unwrap() {
            let f = f.as_str().unwrap();
            assert!(
                rust[name.as_str()].contains(f),
                "{name}: optional `{f}` isn't a field"
            );
        }
    }
    // Nested fields name declared types, and fields those types have.
    for (outer, fields) in index["nested"].as_object().unwrap() {
        for (field, inner) in fields.as_object().unwrap() {
            assert!(
                rust[outer.as_str()].contains(field.as_str()),
                "{outer}.{field}"
            );
            assert!(
                declared.contains_key(inner.as_str().unwrap()),
                "{outer}.{field}"
            );
        }
    }
    for n in index["notifications"].as_array().unwrap() {
        assert!(declared.contains_key(n["params"].as_str().unwrap()));
    }
    // Every type an index entry refers to is declared.
    for m in index["methods"].as_array().unwrap() {
        for k in ["params", "result"] {
            assert!(
                declared.contains_key(m[k].as_str().unwrap()),
                "{}: {k}",
                m["name"]
            );
        }
    }
}

/// What walking every example saw.
#[derive(Default)]
struct Seen {
    /// Keys seen per type, for coverage.
    keys: BTreeMap<String, BTreeSet<String>>,
    succeeded: BTreeSet<String>,
    notified: BTreeSet<String>,
    codes: BTreeSet<i64>,
}

impl Seen {
    /// Records the keys of `value`, a `ty`, and of the types nested in it.
    fn keys(&mut self, ty: &str, value: &Value) {
        let obj = value
            .as_object()
            .unwrap_or_else(|| panic!("{ty}: not an object: {value}"));
        self.keys
            .entry(ty.to_owned())
            .or_default()
            .extend(obj.keys().cloned());
        if let Some(nested) = index()["nested"].get(ty) {
            for (field, inner) in nested.as_object().unwrap() {
                let inner = inner.as_str().unwrap();
                match obj.get(field) {
                    Some(Value::Array(items)) => items.iter().for_each(|i| self.keys(inner, i)),
                    Some(v @ Value::Object(_)) => self.keys(inner, v),
                    _ => {}
                }
            }
        }
    }

    /// Checks a notification the daemon sends.
    fn notification(&mut self, n: &Value, what: &str) {
        let typed: Request = serde_json::from_value(n.clone())
            .unwrap_or_else(|e| panic!("{what}: not a notification: {e}"));
        assert_eq!(typed.id, None, "{what}: a notification has no id");
        round_trip::<Request>(n, "Request", what);
        assert_eq!(
            typed.method,
            EventNotice::NAME,
            "{what}: unknown notification"
        );
        let params = typed.params.unwrap_or(Value::Null);
        round_trip::<Event>(&params, "Event", &format!("{what}: params"));
        self.keys("Event", &params);
        self.notified.insert(typed.method);
    }
}

fn as_list(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(items) => items.clone(),
        Value::Null => vec![],
        other => vec![other.clone()],
    }
}

/// Decodes every example into the typed structs and checks it re-encodes to
/// the same JSON.
fn walk_examples() -> Seen {
    let mut seen = Seen::default();
    for ex in examples() {
        if let Some(n) = &ex.notification {
            seen.notification(n, &ex.name);
            continue;
        }
        for (i, e) in ex.events.iter().enumerate() {
            seen.notification(e, &format!("{}: event {i}", ex.name));
        }
        let requests: Vec<Value> = ex.request.as_ref().map(as_list).unwrap_or_default();
        // Requests that are valid envelopes, by id.
        let mut by_id = BTreeMap::new();
        for r in &requests {
            if let Ok(req) = serde_json::from_value::<Request>(r.clone()) {
                round_trip::<Request>(r, "Request", &format!("{}: request", ex.name));
                seen.keys("Request", r);
                if let Some(id) = &req.id {
                    by_id.insert(serde_json::to_string(id).unwrap(), req);
                }
            }
        }
        if let Value::Array(rs) = &ex.response {
            assert!(
                !rs.is_empty(),
                "{}: an empty response batch is never sent",
                ex.name
            );
        }
        for resp in as_list(&ex.response) {
            let what = format!("{}: response", ex.name);
            round_trip::<Response>(&resp, "Response", &what);
            seen.keys("Response", &resp);
            let typed: Response = serde_json::from_value(resp.clone()).unwrap();
            let request = by_id.get(&serde_json::to_string(&typed.id).unwrap());
            match typed.outcome {
                Outcome::Result(result) => {
                    let req = request.unwrap_or_else(|| panic!("{what}: no request with its id"));
                    // Params are always given in the examples, so both
                    // sides can check them; `{}` when there are none.
                    let params = req
                        .params
                        .clone()
                        .unwrap_or_else(|| panic!("{what}: give the request's params"));
                    let methods = rust_methods();
                    let types = methods
                        .get(req.method.as_str())
                        .unwrap_or_else(|| panic!("{what}: no typed check for {}", req.method));
                    (types.check)(&params, &result, &what);
                    let (pty, rty) = rust_method_types(&req.method);
                    seen.keys(pty, &params);
                    seen.keys(rty, &result);
                    seen.succeeded.insert(req.method.clone());
                }
                Outcome::Error(error) => {
                    let ev = &resp["error"];
                    round_trip::<ErrorObject>(ev, "ErrorObject", &format!("{what}: error"));
                    seen.keys("ErrorObject", ev);
                    let code = ErrorCode::from_code(error.code)
                        .unwrap_or_else(|| panic!("{what}: unknown error code {}", error.code));
                    seen.codes.insert(error.code);
                    match (rust_error_data(code), &error.data) {
                        (Some("ProtocolMismatchData"), Some(data)) => {
                            round_trip::<ProtocolMismatchData>(
                                data,
                                "ProtocolMismatchData",
                                &format!("{what}: data"),
                            );
                            seen.keys("ProtocolMismatchData", data);
                        }
                        (None, None) => {}
                        (ty, data) => panic!("{what}: expected data {ty:?}, got {data:?}"),
                    }
                }
            }
        }
    }
    seen
}

/// `call.accepted` is a frame ahead of an answer, not one of the session's exchanges or
/// an event, so its example is apart from theirs. It's held to what a peer really sends.
#[test]
fn the_call_accepted_example_is_what_a_peer_sends() {
    let example = read_json(&protocol_dir().join("examples/frames/call-accepted.json"));
    let line = example["request"].to_string();
    let frame = vibe_core::rpc::accepted_frame(line.as_bytes(), |m| {
        m == <vibe_core::rpc::TunnelCall as vibe_core::rpc::Method>::NAME
    })
    .expect("a tunnel call gets the frame");
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame, example["frame"]);
    assert_eq!(frame["method"], vibe_core::rpc::CALL_ACCEPTED);
    // The call it's for has the shape a tunnel takes.
    serde_json::from_value::<vibe_core::rpc::TunnelCallParams>(
        example["request"]["params"].clone(),
    )
    .unwrap();
}

#[test]
fn examples_round_trip_through_the_types() {
    walk_examples();
}

#[test]
fn examples_cover_the_contract() {
    let seen = walk_examples();
    for m in METHODS {
        assert!(seen.succeeded.contains(*m), "no successful example for {m}");
    }
    for n in NOTIFICATIONS {
        assert!(
            seen.notified.contains(*n),
            "no example of the notification {n}"
        );
    }
    for code in ErrorCode::ALL {
        // An internal error can't be provoked on purpose, an invalid
        // host.toml needs a broken file, and only a call that's for another host's
        // link says unauthorized; vibed's own tests cover those.
        if !matches!(
            code,
            ErrorCode::InternalError | ErrorCode::HostConfigInvalid | ErrorCode::Unauthorized
        ) {
            assert!(
                seen.codes.contains(&code.code()),
                "no example of {}",
                code.name()
            );
        }
    }
    let declared = &index()["types"];
    for (ty, fields) in rust_types() {
        let mut seen_keys: BTreeSet<&str> = seen
            .keys
            .get(ty)
            .map(|k| k.iter().map(String::as_str).collect())
            .unwrap_or_default();
        // Only a Linux host deletes a removed project's clone, and the
        // examples' world is a Mac; vibed's own tests cover it.
        if ty == "Project" {
            seen_keys.insert("deleted");
        }
        // The examples' `pi` is the owner's own, and their world never tried
        // to download its layer in the background; vibe-env's and vibed's
        // own tests cover those.
        if ty == "PiBinary" {
            seen_keys.insert("managed");
        }
        if ty == "PiVms" {
            seen_keys.insert("error");
        }
        // The examples' world always has a Pi to ask; vibed's own tests cover one
        // with none to be had.
        if ty == "PiModels" {
            seen_keys.insert("error");
        }
        // Only a key pushed to a Linux host goes stale, and only a linked host with
        // its link down has keys pending; vibed's own tests cover those.
        if ty == "ApiKey" {
            seen_keys.insert("stale");
        }
        if ty == "KeyList" {
            seen_keys.insert("pending_on");
        }
        // Only a template that couldn't move by itself says so; vibed's own tests
        // cover it.
        if ty == "ToolboxStatus" {
            seen_keys.insert("rebuild_held");
        }
        // Only a download that fails says so; vibed's own tests cover it.
        if ty == "PiStatus" {
            seen_keys.insert("error");
        }
        // The same of an upgrade.
        if ty == "HostInfo" {
            seen_keys.insert("upgrade_error");
            seen_keys.insert("upgrade_held");
            // Only a linked host with a tunnel has these, which the examples' hosts don't.
            seen_keys.insert("tunnel");
            seen_keys.insert("tunnel_detail");
            // Only one still to be signed in to says so; the examples' hosts have no
            // live link.
            seen_keys.insert("sign_ins");
        }
        // Only a host that may still serve External Address needs it; vibed's own tests
        // cover it.
        if ty == "HostRemoveParams" {
            seen_keys.insert("force");
        }
        // Only a flow that's said something has these, which takes a real person.
        if ty == "SignIn" {
            for key in ["url", "code", "error"] {
                seen_keys.insert(key);
            }
        }
        assert_eq!(
            seen_keys, fields,
            "the examples don't use exactly the fields of {ty}"
        );
        assert!(declared.get(ty).is_some());
    }
}

#[test]
fn a_sign_ins_code_and_a_personal_key_dont_show_in_debug() {
    let complete = ServiceCompleteParams {
        host: Some("vps".into()),
        service: "linear".into(),
        callback_url: "vibeos://oauth/callback?code=the-code".into(),
    };
    let shown = format!("{complete:?}");
    assert!(
        shown.contains("vps") && !shown.contains("the-code"),
        "{shown}"
    );
    let asked = ServiceTokenParams {
        service: "linear".into(),
        rejected: Some("the-token".into()),
    };
    let given = ServiceAccess {
        service: "linear".into(),
        state: ServiceState::Connected,
        access: Some("the-token".into()),
        expires_at: Some(5),
        detail: None,
    };
    let follow = ServiceFollowParams {
        service: "linear".into(),
        owner: Some("vps".into()),
        state: ServiceState::Connected,
        access: Some("the-token".into()),
        expires_at: Some(5),
        detail: None,
    };
    for shown in [
        format!("{asked:?}"),
        format!("{given:?}"),
        format!("{follow:?}"),
    ] {
        assert!(
            shown.contains("linear") && !shown.contains("the-token"),
            "{shown}"
        );
    }
    // And they go only between `vibed`s: nothing from outside can ask for one.
    for method in [ServicesToken::NAME, ServicesFollow::NAME] {
        assert!(!TUNNEL_METHODS.contains(&method), "{method}");
    }
}

/// A host on another build. An older one's row, as a new Mac gets it until the host's
/// upgraded, reads with what's retired left out; and this build's own row says
/// `external`, as a Mac from before External Address was retired can't read one without.
#[test]
fn a_hosts_row_reads_across_external_addresss_retirement() {
    let older = json!({
        "name": "local", "os": "linux", "label": "vps", "link": "local", "external": true,
        "mcp": true, "missing": [], "url": "https://vps.example.com/mcp", "tunnel": "up",
        "external_changed_at": 1, "external_detail": "can't listen on port 443",
        "needs_admin": ["port_443", "git"],
    });
    let row: HostInfo = serde_json::from_value(older).unwrap();
    assert_eq!(row.needs_admin, [vibe_core::model::AdminNeed::Git]);
    let ours = serde_json::to_value(HostInfo {
        external: false,
        ..row
    })
    .unwrap();
    assert_eq!(ours["external"], false);
    for gone in ["url", "external_changed_at", "external_detail"] {
        assert!(ours.get(gone).is_none(), "{gone}: {ours}");
    }
}

/// Every file under `dir`, for what the Swift app can be held to from here.
fn swift_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            swift_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "swift") {
            out.push(path);
        }
    }
}

/// VibeOS signs nobody in to Pi (#158): no call does, and nothing in the app offers
/// to, while Pi's status, install and forget and its model list all stay.
#[test]
fn the_contract_and_the_app_have_no_pi_sign_in_and_keep_pis_list() {
    let index = std::fs::read_to_string(protocol_dir().join("vibed-rpc.json")).unwrap();
    for gone in ["pi.login", "PiLogin", "PiPromptKind", "oauth", "api_key"] {
        assert!(!index.contains(gone), "{gone} is back in the contract");
    }
    for kept in [
        PiStatusGet::NAME,
        PiInstall::NAME,
        PiForget::NAME,
        PiModelsGet::NAME,
    ] {
        assert!(METHODS.contains(&kept), "{kept}");
    }
    assert!(!METHODS.iter().any(|m| m.starts_with("pi.login")));

    let root = protocol_dir().join("../swift/VibeOS");
    let mut files = Vec::new();
    swift_sources(&root.join("Sources"), &mut files);
    assert!(!files.is_empty());
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        for gone in [
            "PiSignIn",
            "piSignIn",
            "piProviderToSignIn",
            "piHasNoLogin",
            "pi_sign_in",
            "PiLogin",
            "pi.login",
            "Sign In to a Provider",
        ] {
            assert!(!text.contains(gone), "{gone} in {}", file.display());
        }
    }
    let sources = root.join("Sources/VibeOS");
    let picker = std::fs::read_to_string(sources.join("PiModelPicker.swift")).unwrap();
    assert!(
        picker.contains("PiModelsGet.self"),
        "the list is still asked for"
    );
    assert!(!picker.contains("Sign In"), "the picker offers a sign-in");
    let agents = std::fs::read_to_string(sources.join("AgentsPane.swift")).unwrap();
    assert!(
        !agents.contains("Sign In"),
        "Settings → Agents offers a sign-in"
    );
    for kept in ["PiStatusGet.self", "PiInstall.self", "PiForget.self"] {
        assert!(agents.contains(kept), "{kept}");
    }
    // Other sign-ins are nothing to do with this.
    let hosts = std::fs::read_to_string(sources.join("SettingsView.swift")).unwrap();
    assert!(hosts.contains("Sign In to GitHub"));
    assert!(sources.join("SignInView.swift").is_file());
}

/// What the app says of hosts and MCP, held here as Swift can't be built on every machine
/// (#158): no sample agent in Add Linux Host, one way to say a Tailscale toggle, and a key
/// name that reads as one and is one.
#[test]
fn hosts_and_keys_say_things_one_way() {
    let sources = protocol_dir().join("../swift/VibeOS/Sources/VibeOS");
    let read = |name: &str| std::fs::read_to_string(sources.join(name)).unwrap();
    assert!(!read("AddHostView.swift").contains("quiet-amber-otter"));
    let settings = read("SettingsView.swift");
    for said in [
        "Serve MCP on this Mac's Tailscale address",
        "Serve MCP on \\(host.name)'s Tailscale address",
        "Stop serving MCP on \\(host.name)'s Tailscale address?",
    ] {
        assert!(settings.contains(said), "{said}");
    }
    for gone in ["Also serve MCP", "Tailscale name", "Update vibed on"] {
        assert!(!settings.contains(gone), "{gone}");
    }
    assert!(settings.contains("Text(hostStatusLine(host))"));
    let example = "Claude Code on my laptop";
    assert!(settings.contains(&format!("prompt: Text(\"{example}\")")));
    assert_eq!(vibe_core::model::validate_key_name(example), Ok(()));
}
