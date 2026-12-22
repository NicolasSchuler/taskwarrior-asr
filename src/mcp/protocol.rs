//! MCP protocol revisions and the two eras that carry them (FEAT-7).
//!
//! Legacy revisions (2024-11-05 to 2025-11-25) agree on a version once, with `initialize`.
//! The modern revision 2026-07-28 has no handshake: every request names its version and the
//! client's capabilities in `params._meta`, and the client may ask `server/discover` first. A
//! connection is pinned to the era of the first request other than `server/discover`, as in
//! the reference TypeScript SDK: a request without the modern claim (or `initialize`) pins
//! legacy, and from then on everything behaves exactly as before 2026-07-28 support existed.

use serde_json::{Value, json};

/// `_meta` key naming the protocol revision of one modern request.
pub(super) const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// `_meta` key with the client's capabilities for one modern request (required).
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
/// `_meta` key identifying the server in every modern result.
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// JSON-RPC: the parameters are not acceptable.
pub(super) const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC: the server failed, for example because Taskwarrior did.
pub(super) const INTERNAL_ERROR: i64 = -32603;
/// 2026-07-28: the request names a revision this server does not serve per request.
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// An MCP protocol revision this server speaks. What a result may contain depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ProtocolVersion {
    V2024_11_05,
    V2025_03_26,
    V2025_06_18,
    V2025_11_25,
    V2026_07_28,
}

impl ProtocolVersion {
    /// Legacy revisions `initialize` negotiates, newest first. A client asking for a version
    /// not listed here (including a modern one) gets the newest.
    pub(super) const SUPPORTED: [Self; 4] = [
        Self::V2025_11_25,
        Self::V2025_06_18,
        Self::V2025_03_26,
        Self::V2024_11_05,
    ];

    /// Modern revisions a request may name in `_meta`, newest first. Only these are listed in
    /// `server/discover` and in `UnsupportedProtocolVersion` errors: a legacy revision needs
    /// `initialize`, which still works.
    pub(super) const MODERN: [Self; 1] = [Self::V2026_07_28];

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::V2024_11_05 => "2024-11-05",
            Self::V2025_03_26 => "2025-03-26",
            Self::V2025_06_18 => "2025-06-18",
            Self::V2025_11_25 => "2025-11-25",
            Self::V2026_07_28 => "2026-07-28",
        }
    }

    pub(super) fn negotiate(requested: Option<&str>) -> Self {
        Self::SUPPORTED
            .into_iter()
            .find(|v| Some(v.as_str()) == requested)
            .unwrap_or(Self::SUPPORTED[0])
    }

    /// Served per request, without `initialize`.
    pub(super) fn is_modern(self) -> bool {
        self >= Self::V2026_07_28
    }

    /// Tool `annotations` (read-only, destructive and idempotent hints) exist from 2025-03-26.
    pub(super) fn has_tool_annotations(self) -> bool {
        self >= Self::V2025_03_26
    }

    /// `structuredContent`, `outputSchema` and the top-level `title` of tools exist from
    /// 2025-06-18.
    pub(super) fn has_structured_content(self) -> bool {
        self >= Self::V2025_06_18
    }

    /// `title` of prompts, their arguments and resource templates exists from 2025-06-18.
    pub(super) fn has_titles(self) -> bool {
        self >= Self::V2025_06_18
    }

    /// The server capabilities this revision defines. Every revision has prompts, resource
    /// templates and `completion/complete`; the `completions` capability that announces the
    /// last exists from 2025-03-26.
    pub(super) fn capabilities(self) -> Value {
        let mut capabilities = json!({ "tools": {}, "resources": {}, "prompts": {} });
        if self >= Self::V2025_03_26 {
            capabilities["completions"] = json!({});
        }
        capabilities
    }
}

/// The era a connection has settled on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Era {
    /// Nothing but `server/discover` (or nothing at all) yet.
    #[default]
    Undecided,
    Legacy,
    Modern,
}

/// A JSON-RPC error to answer with.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub(super) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn unsupported_version(requested: &str) -> Self {
        Self {
            code: UNSUPPORTED_PROTOCOL_VERSION,
            message: format!(
                "Unsupported protocol version: this server serves {} per request; use `initialize` for {}",
                modern_versions().join(", "),
                ProtocolVersion::SUPPORTED
                    .map(ProtocolVersion::as_str)
                    .join(", ")
            ),
            data: Some(json!({ "supported": modern_versions(), "requested": requested })),
        }
    }
}

fn modern_versions() -> Vec<&'static str> {
    ProtocolVersion::MODERN
        .map(ProtocolVersion::as_str)
        .to_vec()
}

/// How to answer one request.
#[derive(Debug, PartialEq)]
pub(super) enum Route {
    /// As a legacy request, at the version the session negotiated.
    Legacy,
    /// Statelessly, at the revision the request names.
    Modern(ProtocolVersion),
    Reject(RpcError),
}

/// Route a request with `method` and `params` on a connection in `era`. Returns the route and
/// the era the connection is pinned to afterwards.
pub(super) fn route(era: Era, method: &str, params: &Value) -> (Route, Era) {
    let claim = params
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get(META_PROTOCOL_VERSION));
    match (era, claim) {
        (Era::Legacy, _) => (Route::Legacy, Era::Legacy),
        (Era::Undecided, None) => (Route::Legacy, Era::Legacy),
        (Era::Modern, None) if method == "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            (Route::Reject(RpcError::unsupported_version(requested)), era)
        }
        (Era::Modern, None) => (
            Route::Reject(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "Invalid params: this connection uses MCP {}, so every request needs `_meta[\"{META_PROTOCOL_VERSION}\"]` and `_meta[\"{META_CLIENT_CAPABILITIES}\"]`",
                    modern_versions().join(", ")
                ),
            )),
            era,
        ),
        (_, Some(claim)) => match check_envelope(claim, params) {
            Ok(version) => {
                // A discovery probe leaves the client free to fall back to `initialize`.
                let pinned = if method == "server/discover" {
                    era
                } else {
                    Era::Modern
                };
                (Route::Modern(version), pinned)
            }
            Err(error) => (Route::Reject(error), era),
        },
    }
}

/// Check a modern request's `_meta`: a supported version, then the required capabilities.
fn check_envelope(claim: &Value, params: &Value) -> Result<ProtocolVersion, RpcError> {
    let Some(requested) = claim.as_str() else {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!("Invalid params: `_meta[\"{META_PROTOCOL_VERSION}\"]` must be a string"),
        ));
    };
    let version = ProtocolVersion::MODERN
        .into_iter()
        .find(|v| v.as_str() == requested)
        .ok_or_else(|| RpcError::unsupported_version(requested))?;
    let capabilities = params["_meta"].get(META_CLIENT_CAPABILITIES);
    if !capabilities.is_some_and(Value::is_object) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!("Invalid params: `_meta[\"{META_CLIENT_CAPABILITIES}\"]` must be an object"),
        ));
    }
    Ok(version)
}

/// How long a modern client may reuse a result, and with whom.
#[derive(Clone, Copy, Debug)]
pub(super) enum Caching {
    /// Not one of the methods that carry caching hints.
    None,
    /// The same for the life of this server process (lists of tools, prompts, templates).
    /// `public` when it names nothing of the user's, such as a locked project.
    Static { public: bool },
    /// Task data: stale at once, never shared.
    Fresh,
}

/// Add what 2026-07-28 requires of every result: `resultType`, the server's identity and, for
/// the listed methods, caching hints.
pub(super) fn decorate_modern(result: &mut Value, caching: Caching) {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({ META_SERVER_INFO: server_info() });
    let hints = match caching {
        Caching::None => None,
        Caching::Static { public: true } => Some((3_600_000, "public")),
        Caching::Static { public: false } => Some((3_600_000, "private")),
        Caching::Fresh => Some((0, "private")),
    };
    if let Some((ttl_ms, scope)) = hints {
        result["ttlMs"] = json!(ttl_ms);
        result["cacheScope"] = json!(scope);
    }
}

pub(super) fn server_info() -> Value {
    json!({ "name": "taskvoice", "version": env!("CARGO_PKG_VERSION") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modern(version: &str) -> Value {
        json!({"_meta": {
            META_PROTOCOL_VERSION: version,
            META_CLIENT_CAPABILITIES: {},
            "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
        }})
    }

    #[test]
    fn the_first_request_pins_the_era_and_discovery_pins_nothing() {
        let legacy = json!({"protocolVersion": "2025-11-25", "capabilities": {}});
        assert_eq!(
            route(Era::Undecided, "initialize", &legacy),
            (Route::Legacy, Era::Legacy)
        );
        // A claim-less request before `initialize` is legacy, as it always was.
        assert_eq!(
            route(Era::Undecided, "tools/list", &json!({})),
            (Route::Legacy, Era::Legacy)
        );
        // Once legacy, a modern claim changes nothing.
        assert_eq!(
            route(Era::Legacy, "server/discover", &modern("2026-07-28")),
            (Route::Legacy, Era::Legacy)
        );

        let v = ProtocolVersion::V2026_07_28;
        assert_eq!(
            route(Era::Undecided, "server/discover", &modern("2026-07-28")),
            (Route::Modern(v), Era::Undecided)
        );
        assert_eq!(
            route(Era::Undecided, "tools/list", &modern("2026-07-28")),
            (Route::Modern(v), Era::Modern)
        );
        let (route_after, era) = route(Era::Modern, "initialize", &legacy);
        assert_eq!(era, Era::Modern);
        let Route::Reject(error) = route_after else {
            panic!("{route_after:?}")
        };
        assert_eq!(error.code, UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(
            error.data,
            Some(json!({"supported": ["2026-07-28"], "requested": "2025-11-25"}))
        );
        let (missing, _) = route(Era::Modern, "tools/list", &json!({}));
        assert!(matches!(
            missing,
            Route::Reject(RpcError {
                code: INVALID_PARAMS,
                ..
            })
        ));
    }

    #[test]
    fn envelopes_are_checked_version_first() {
        for (params, code) in [
            (modern("2025-11-25"), UNSUPPORTED_PROTOCOL_VERSION),
            (modern("2099-01-01"), UNSUPPORTED_PROTOCOL_VERSION),
            (
                json!({"_meta": {META_PROTOCOL_VERSION: 20260728}}),
                INVALID_PARAMS,
            ),
            (
                json!({"_meta": {META_PROTOCOL_VERSION: "2026-07-28"}}),
                INVALID_PARAMS,
            ),
            (
                json!({"_meta": {META_PROTOCOL_VERSION: "2026-07-28", META_CLIENT_CAPABILITIES: []}}),
                INVALID_PARAMS,
            ),
        ] {
            let (routed, era) = route(Era::Undecided, "tools/list", &params);
            assert_eq!(era, Era::Undecided, "an error pins nothing: {params}");
            match routed {
                Route::Reject(error) => assert_eq!(error.code, code, "{params}"),
                other => panic!("{params}: {other:?}"),
            }
        }
        // `_meta` that is not an object carries no claim.
        assert_eq!(
            route(Era::Undecided, "tools/list", &json!({"_meta": "x"})).0,
            Route::Legacy
        );
    }

    #[test]
    fn modern_results_carry_type_identity_and_caching_hints() {
        let mut listed = json!({"tools": []});
        decorate_modern(&mut listed, Caching::Static { public: true });
        assert_eq!(listed["resultType"], "complete");
        assert_eq!(listed["_meta"][META_SERVER_INFO]["name"], "taskvoice");
        assert_eq!(listed["ttlMs"], 3_600_000);
        assert_eq!(listed["cacheScope"], "public");
        let mut read = json!({"contents": []});
        decorate_modern(&mut read, Caching::Fresh);
        assert_eq!(
            (read["ttlMs"].clone(), read["cacheScope"].clone()),
            (json!(0), json!("private"))
        );
        let mut called = json!({"content": []});
        decorate_modern(&mut called, Caching::None);
        assert!(called.get("ttlMs").is_none());

        assert_eq!(
            ProtocolVersion::negotiate(Some("2026-07-28")),
            ProtocolVersion::V2025_11_25,
            "initialize never negotiates the modern revision"
        );
    }
}
