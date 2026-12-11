pub(crate) mod auth;
pub(crate) mod parser;
pub(crate) mod routes;

use crate::http::auth::{ApiAuthMode, RequestAuth};
use crate::http::parser::{read_http_request, MAX_CONCURRENT_API_CONNS};
use crate::http::routes::{api_error_details, handle_http_request};
use crate::state::AgentContext;
use crate::tls::extract_client_identity;
use rustls::{ServerConnection, StreamOwned};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub(crate) fn start_status_server(ctx: AgentContext, api_auth: ApiAuthMode) {
    if let ApiAuthMode::DisabledMissingPki { ref reason } = api_auth {
        println!("[LIFERAFT] API_LISTENER_DISABLED reason={reason}");
        return;
    }

    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind("0.0.0.0:8443") else {
            eprintln!("[LIFERAFT] WARN could not bind API listener on :8443");
            return;
        };
        match &api_auth {
            ApiAuthMode::Mtls { source, .. } => {
                println!("[LIFERAFT] HTTPS_MTLS_LISTENING addr=0.0.0.0:8443 pki_source={source}");
            }
            ApiAuthMode::DevHttp {
                allow_insecure_writes,
            } => {
                println!(
                    "[LIFERAFT] HTTP_STATUS_LISTENING addr=0.0.0.0:8443 mode={} insecure_writes={allow_insecure_writes}",
                    api_auth.mode_label()
                );
            }
            ApiAuthMode::DisabledMissingPki { .. } => return,
        }
        serve_api_listener(listener, ctx, api_auth);
    });
}

struct ConnSlotGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn_slot(active: &Arc<AtomicUsize>, max: usize) -> Option<ConnSlotGuard> {
    let mut cur = active.load(Ordering::Acquire);
    loop {
        if cur >= max {
            return None;
        }
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                return Some(ConnSlotGuard {
                    active: Arc::clone(active),
                });
            }
            Err(next) => cur = next,
        }
    }
}

pub(crate) fn serve_api_listener(listener: TcpListener, ctx: AgentContext, api_auth: ApiAuthMode) {
    serve_api_listener_with_limit(listener, ctx, api_auth, MAX_CONCURRENT_API_CONNS);
}

pub(crate) fn serve_api_listener_with_limit(
    listener: TcpListener,
    ctx: AgentContext,
    api_auth: ApiAuthMode,
    max_conns: usize,
) {
    let active_conns = Arc::new(AtomicUsize::new(0));
    for mut stream in listener.incoming().flatten() {
        let Some(slot) = try_acquire_conn_slot(&active_conns, max_conns) else {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let body = api_error_details(
                "overloaded",
                "API concurrency limit reached; retry shortly",
                serde_json::json!({ "maxConcurrentConnections": max_conns }),
            );
            match &api_auth {
                ApiAuthMode::DevHttp { .. } => {
                    let _ = stream.set_nonblocking(true);
                    let mut drain = [0u8; 512];
                    let _ = stream.read(&mut drain);
                    let _ = stream.set_nonblocking(false);
                    write_http_json_response(
                        &mut stream,
                        "HTTP/1.1 503 Service Unavailable",
                        &body,
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                ApiAuthMode::Mtls { config, .. } => {
                    if let Ok(mut conn) = ServerConnection::new(Arc::clone(config)) {
                        if conn.complete_io(&mut stream).is_ok() {
                            let mut tls_stream = StreamOwned::new(conn, stream);
                            write_http_json_response(
                                &mut tls_stream,
                                "HTTP/1.1 503 Service Unavailable",
                                &body,
                            );
                            tls_stream.conn.send_close_notify();
                            let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
                        }
                    }
                }
                ApiAuthMode::DisabledMissingPki { .. } => {}
            }
            continue;
        };

        let ctx_c = ctx.clone();
        let auth_c = api_auth.clone();
        let spawn_res = thread::Builder::new()
            .name("api-worker".to_string())
            .spawn(move || {
                let _slot = slot;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                handle_api_connection(stream, &ctx_c, &auth_c);
            });
        if spawn_res.is_err() {
            eprintln!("[LIFERAFT] WARN failed to spawn api-worker thread");
        }
    }
}

fn write_http_json_response<W: Write>(stream: &mut W, status_line: &str, body: &str) {
    let resp = format!(
        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

pub(crate) fn handle_api_connection(
    mut stream: TcpStream,
    ctx: &AgentContext,
    api_auth: &ApiAuthMode,
) {
    match api_auth {
        ApiAuthMode::Mtls { config, .. } => {
            let Ok(mut conn) = ServerConnection::new(Arc::clone(config)) else {
                return;
            };
            if conn.complete_io(&mut stream).is_err() {
                return;
            }
            let auth = match conn.peer_certificates().and_then(|certs| certs.first()) {
                Some(leaf) => RequestAuth::Mtls(extract_client_identity(leaf.as_ref())),
                None => RequestAuth::Mtls(Err("missing verified client certificate".to_string())),
            };
            let mut tls_stream = StreamOwned::new(conn, stream);
            let (status_line, body) = match read_http_request(&mut tls_stream) {
                Ok(req) => handle_http_request(&req, ctx, &auth),
                Err(err) => match err.to_http_response() {
                    Some(resp) => resp,
                    None => return,
                },
            };
            write_http_json_response(&mut tls_stream, status_line, &body);
            tls_stream.conn.send_close_notify();
            let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
        }
        ApiAuthMode::DevHttp {
            allow_insecure_writes,
        } => {
            let (status_line, body) = match read_http_request(&mut stream) {
                Ok(req) => {
                    let auth = RequestAuth::DevHttp {
                        allow_insecure_writes: *allow_insecure_writes,
                    };
                    handle_http_request(&req, ctx, &auth)
                }
                Err(err) => match err.to_http_response() {
                    Some(resp) => resp,
                    None => return,
                },
            };
            write_http_json_response(&mut stream, status_line, &body);
        }
        ApiAuthMode::DisabledMissingPki { .. } => {}
    }
}
