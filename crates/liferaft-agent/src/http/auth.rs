use crate::http::parser::HttpRequest;
use crate::http::routes::{api_error, api_error_details};
use crate::tls::{build_mtls_server_config, discover_tls_bundle, ApiRole, ClientIdentity};
use liferaft_core::esp::EspBootstrapConfig;
use rustls::ServerConfig;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub(crate) enum ApiAuthMode {
    Mtls {
        source: String,
        config: Arc<ServerConfig>,
    },
    DevHttp {
        allow_insecure_writes: bool,
    },
    DisabledMissingPki {
        reason: String,
    },
}

impl ApiAuthMode {
    pub(crate) fn mode_label(&self) -> &'static str {
        match self {
            ApiAuthMode::Mtls { .. } => "https-mtls",
            ApiAuthMode::DevHttp {
                allow_insecure_writes: false,
            } => "dev-http-readonly",
            ApiAuthMode::DevHttp {
                allow_insecure_writes: true,
            } => "dev-http-insecure",
            ApiAuthMode::DisabledMissingPki { .. } => "disabled-missing-pki",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum RequestAuth {
    Mtls(Result<ClientIdentity, String>),
    DevHttp { allow_insecure_writes: bool },
}

pub(crate) fn resolve_api_auth_mode(
    profile: &str,
    esp_cfg: &EspBootstrapConfig,
    params: &HashMap<String, String>,
    initramfs_pki_dir: &Path,
) -> ApiAuthMode {
    match discover_tls_bundle(&esp_cfg.tls, initramfs_pki_dir) {
        Ok(Some(bundle)) => {
            match build_mtls_server_config(
                &bundle.ca_pem,
                &bundle.node_cert_pem,
                &bundle.node_key_pem,
            ) {
                Ok(config) => ApiAuthMode::Mtls {
                    source: bundle.source,
                    config,
                },
                Err(err) => ApiAuthMode::DisabledMissingPki {
                    reason: format!(
                        "invalid mTLS PKI bundle from {}: {err}; refusing plaintext HTTP fallback",
                        bundle.source
                    ),
                },
            }
        }
        Ok(None) => {
            if profile == "prod" {
                ApiAuthMode::DisabledMissingPki {
                    reason: "prod profile requires complete mTLS PKI bundle (ca.crt, node.crt, node.key); refusing plaintext HTTP listener on :8443".to_string(),
                }
            } else {
                let allow_insecure_writes = esp_cfg.allow_insecure_dev_api.unwrap_or_else(|| {
                    params
                        .get("liferaft.allow_insecure_dev_api")
                        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                        .unwrap_or(false)
                });
                ApiAuthMode::DevHttp {
                    allow_insecure_writes,
                }
            }
        }
        Err(err) => ApiAuthMode::DisabledMissingPki {
            reason: format!(
                "incomplete/unreadable mTLS PKI bundle ({err}); refusing plaintext HTTP fallback"
            ),
        },
    }
}

pub(crate) fn request_wants_storage_commit(req: &HttpRequest) -> bool {
    let query_confirm = req.query.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(k, v)| k == "confirm" && (v == "1" || v.eq_ignore_ascii_case("true")))
    });
    let header_confirm = req
        .headers
        .get("x-liferaft-confirm")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    query_confirm || header_confirm
}

pub(crate) fn required_role_for_route(
    req: &HttpRequest,
) -> Result<ApiRole, (&'static str, String)> {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/")
        | ("GET", "/v1/healthz")
        | ("GET", "/v1/capabilities")
        | ("GET", "/v1/status")
        | ("GET", "/v1/boot/status")
        | ("GET", "/v1/boot/config")
        | ("GET", "/v1/boot/targets")
        | ("GET", "/v1/crash")
        | ("GET", "/v1/diagnostics/crash")
        | ("GET", "/v1/diagnostics/hardware")
        | ("GET", "/v1/storage/inspect")
        | ("POST", "/v1/storage/plan") => Ok(ApiRole::ReadOnly),
        ("PUT", "/v1/boot/config") | ("POST", "/v1/uki/upgrade") | ("POST", "/v1/uki/rollback") => {
            Ok(ApiRole::Admin)
        }
        ("POST", "/v1/storage/apply") | ("POST", "/v1/boot/target/stage") => {
            if request_wants_storage_commit(req) {
                Ok(ApiRole::Admin)
            } else {
                Ok(ApiRole::ReadOnly)
            }
        }
        ("POST", "/v1/boot/kexec")
        | ("POST", "/v1/boot/hold")
        | ("POST", "/v1/crash/upload")
        | ("POST", "/v1/power/reset") => Ok(ApiRole::BmcAutomation),
        (
            _,
            "/"
            | "/v1/healthz"
            | "/v1/capabilities"
            | "/v1/status"
            | "/v1/boot/status"
            | "/v1/boot/config"
            | "/v1/boot/targets"
            | "/v1/boot/hold"
            | "/v1/crash"
            | "/v1/crash/upload"
            | "/v1/diagnostics/crash"
            | "/v1/diagnostics/hardware"
            | "/v1/storage/inspect"
            | "/v1/storage/plan"
            | "/v1/storage/apply"
            | "/v1/boot/target/stage"
            | "/v1/boot/kexec"
            | "/v1/power/reset"
            | "/v1/uki/upgrade"
            | "/v1/uki/rollback",
        ) => Err((
            "HTTP/1.1 405 Method Not Allowed",
            api_error(
                "method_not_allowed",
                format!("method {} not allowed for {}", req.method, req.path),
            ),
        )),
        _ => Err((
            "HTTP/1.1 404 Not Found",
            api_error(
                "not_found",
                format!("unknown endpoint: {} {}", req.method, req.path),
            ),
        )),
    }
}

pub(crate) fn authorize_request(
    req: &HttpRequest,
    auth: &RequestAuth,
) -> Result<ApiRole, (&'static str, String)> {
    let required = required_role_for_route(req)?;
    match auth {
        RequestAuth::Mtls(Ok(identity)) => {
            if identity.role >= required {
                Ok(identity.role)
            } else {
                Err((
                    "HTTP/1.1 403 Forbidden",
                    api_error_details(
                        "forbidden",
                        format!(
                            "client role '{}' is not permitted for {} {} (requires '{}')",
                            identity.role.as_str(),
                            req.method,
                            req.path,
                            required.as_str()
                        ),
                        serde_json::json!({
                            "actualRole": identity.role.as_str(),
                            "requiredRole": required.as_str(),
                        }),
                    ),
                ))
            }
        }
        RequestAuth::Mtls(Err(reason)) => Err((
            "HTTP/1.1 403 Forbidden",
            api_error("forbidden", reason.clone()),
        )),
        RequestAuth::DevHttp {
            allow_insecure_writes,
        } => {
            if required == ApiRole::ReadOnly || *allow_insecure_writes {
                Ok(if *allow_insecure_writes {
                    ApiRole::Admin
                } else {
                    ApiRole::ReadOnly
                })
            } else {
                Err((
                    "HTTP/1.1 403 Forbidden",
                    api_error(
                        "forbidden",
                        "unauthenticated management writes are disabled on plaintext HTTP; configure mTLS PKI or set LIFERAFT_ALLOW_INSECURE_DEV_API=1 / liferaft.allow_insecure_dev_api=1 in dev mode",
                    ),
                ))
            }
        }
    }
}
