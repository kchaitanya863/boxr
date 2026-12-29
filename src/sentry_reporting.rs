use sentry::protocol::{Event, Exception, Level};
use sentry::{ClientOptions, Envelope, Transport};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(2);
const TEST_MESSAGE: &str = "boxr Sentry diagnostic test event";

fn parse_dsn(value: Option<&str>) -> Result<Option<sentry::types::Dsn>, ()> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => value.parse().map(Some).map_err(|_| ()),
    }
}

fn test_event_enabled(dsn_enabled: bool, value: Option<&str>) -> bool {
    dsn_enabled && value == Some("1")
}

// Sentry's HTTP transport creates a thread. Delay it until an event is sent so
// Linux namespace operations can still run in a single-threaded process.
struct LazyTransport {
    options: ClientOptions,
    inner: OnceLock<Arc<dyn Transport>>,
}

impl Transport for LazyTransport {
    fn send_envelope(&self, envelope: Envelope) {
        self.inner
            .get_or_init(|| {
                let client = reqwest::Client::builder()
                    .timeout(TIMEOUT)
                    .connect_timeout(TIMEOUT)
                    .build();
                match client {
                    Ok(client) => Arc::new(sentry::transports::ReqwestHttpTransport::with_client(
                        &self.options,
                        client,
                    )),
                    Err(_) => Arc::new(DisabledTransport),
                }
            })
            .send_envelope(envelope);
    }

    fn flush(&self, timeout: Duration) -> bool {
        self.inner
            .get()
            .is_none_or(|transport| transport.flush(timeout))
    }

    fn shutdown(&self, timeout: Duration) -> bool {
        self.inner.get().is_none_or(|transport| {
            let drained = transport.shutdown(timeout);
            if !drained {
                // The SDK transport joins its worker on drop, even after a timeout.
                // Keep it alive until process exit instead of blocking shutdown.
                std::mem::forget(Arc::clone(transport));
            }
            drained
        })
    }
}

struct DisabledTransport;

impl Transport for DisabledTransport {
    fn send_envelope(&self, _envelope: Envelope) {}
}

fn scrub_event(event: Event<'static>) -> Event<'static> {
    let diagnostic = event.message.as_deref() == Some(TEST_MESSAGE);
    let is_panic = event.level == Level::Fatal;
    let mut clean = Event {
        event_id: event.event_id,
        timestamp: event.timestamp,
        level: event.level,
        platform: "native".into(),
        release: Some(concat!("boxr@", env!("CARGO_PKG_VERSION")).into()),
        message: Some(
            if diagnostic {
                TEST_MESSAGE
            } else if is_panic {
                "boxr panic"
            } else {
                "boxr top-level error"
            }
            .into(),
        ),
        ..Default::default()
    };
    if is_panic {
        clean.exception = vec![Exception {
            ty: "panic".into(),
            value: Some("Panic details redacted".into()),
            ..Default::default()
        }]
        .into();
    }
    clean.tags.insert("os".into(), std::env::consts::OS.into());
    clean
        .tags
        .insert("release".into(), env!("CARGO_PKG_VERSION").into());
    clean
}

pub fn init() -> Option<sentry::ClientInitGuard> {
    let dsn = match parse_dsn(std::env::var("BOXR_SENTRY_DSN").ok().as_deref()) {
        Ok(Some(dsn)) => dsn,
        Ok(None) => return None,
        Err(()) => {
            eprintln!("Warning: ignoring invalid BOXR_SENTRY_DSN");
            return None;
        }
    };
    let options = ClientOptions {
        dsn: Some(dsn),
        release: Some(concat!("boxr@", env!("CARGO_PKG_VERSION")).into()),
        default_integrations: false,
        send_default_pii: false,
        shutdown_timeout: TIMEOUT,
        before_send: Some(Arc::new(|event| Some(scrub_event(event)))),
        transport: Some(Arc::new(|options: &ClientOptions| -> Arc<dyn Transport> {
            let mut options = options.clone();
            options.transport = None;
            Arc::new(LazyTransport {
                options,
                inner: OnceLock::new(),
            })
        })),
        ..Default::default()
    }
    .add_integration(sentry::integrations::panic::PanicIntegration::new());
    Some(sentry::init(options))
}

pub fn run_test_event(enabled: bool) -> bool {
    if !test_event_enabled(
        enabled,
        std::env::var("BOXR_SENTRY_TEST_EVENT").ok().as_deref(),
    ) {
        return false;
    }
    sentry::capture_message(TEST_MESSAGE, Level::Info);
    true
}

pub fn capture_error() {
    sentry::capture_message("boxr top-level error", Level::Error);
}

pub fn report_error() {
    capture_error();
    flush();
}

fn flush() {
    if let Some(client) = sentry::Hub::current().client() {
        client.flush(Some(TIMEOUT));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dsn_parsing_is_opt_in() {
        assert!(parse_dsn(None).unwrap().is_none());
        assert!(parse_dsn(Some("  ")).unwrap().is_none());
        assert!(parse_dsn(Some("not a dsn")).is_err());
        assert!(
            parse_dsn(Some("https://key@example.com/42"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn diagnostic_requires_dsn_and_exact_flag() {
        assert!(!test_event_enabled(false, Some("1")));
        assert!(!test_event_enabled(true, None));
        assert!(!test_event_enabled(true, Some("true")));
        assert!(test_event_enabled(true, Some("1")));
    }

    #[test]
    fn scrubber_discards_untrusted_event_data() {
        let secret = "alice host.example /home/alice/private C:\\Users\\alice\\secret TOKEN=secret container=web image=private/image:tag";
        let event: Event<'static> = serde_json::from_value(json!({
            "level": "fatal",
            "message": secret,
            "server_name": secret,
            "environment": secret,
            "user": {"username": secret},
            "exception": {"values": [{"type": secret, "value": secret, "stacktrace": {"frames": [{"filename": secret}]}}]},
            "breadcrumbs": {"values": [{"message": secret, "data": {"name": secret}}]},
            "extra": {"secret": {"nested": secret}},
            "tags": {"container": secret, "image": secret}
        })).unwrap();
        let scrubbed = scrub_event(event);
        let serialized = serde_json::to_string(&scrubbed).unwrap();
        for value in [
            "alice",
            "host.example",
            "/home",
            "TOKEN",
            "secret",
            "web",
            "private/image",
        ] {
            assert!(!serialized.contains(value), "leaked {value}: {serialized}");
        }
        assert_eq!(scrubbed.message.as_deref(), Some("boxr panic"));
        assert_eq!(scrubbed.exception.values[0].ty, "panic");
        assert!(scrubbed.breadcrumbs.values.is_empty());
        assert!(scrubbed.extra.is_empty());
        assert_eq!(scrubbed.tags.len(), 2);
    }

    #[test]
    fn diagnostic_label_survives_scrubbing() {
        let event = Event {
            message: Some(TEST_MESSAGE.into()),
            level: Level::Info,
            ..Default::default()
        };
        assert_eq!(scrub_event(event).message.as_deref(), Some(TEST_MESSAGE));
    }
}
