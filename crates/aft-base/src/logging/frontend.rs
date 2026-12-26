use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::{self, Write as _};
use std::sync::OnceLock;
use std::time::SystemTime;

use log::Log as _;
use tracing::field::{Field, Visit};
use tracing::{span, subscriber::Interest, Event, Level, Metadata};

use super::{canonical_slog_target, TeeWriter, LOG_WRITE_HEALTH};

pub(super) fn render_log(level: log::Level, target: &str, message: &str) -> String {
    render_line(
        SystemTime::now(),
        &tracing_level(level),
        target,
        message,
        &[],
    )
}

pub(super) fn render_line(
    at: SystemTime,
    level: &Level,
    target: &str,
    message: &str,
    fields: &[(String, String)],
) -> String {
    let logger = if target.starts_with("aft::lsp") || target.starts_with("aft_lsp") {
        "aft.lsp"
    } else {
        "aft"
    };
    let message = redact_before_escaping(message);
    let mut line = crate::log_ctx::with_bound(|bound| {
        cortexkit_log::render_line(at, level, logger, bound, &message, fields)
    });
    line.push('\n');
    line
}

fn redact_before_escaping(value: &str) -> Cow<'_, str> {
    // Escaping a break changes a token boundary: a key at the start of the
    // next line would touch the `n` in `\n`. Keep masking it as we did before
    // the renderer escaped controls. The sink still masks the final bytes.
    if value.chars().any(char::is_control) {
        crate::log_redact::aft_redactor(value)
    } else {
        Cow::Borrowed(value)
    }
}

fn tracing_level(level: log::Level) -> Level {
    match level {
        log::Level::Error => Level::ERROR,
        log::Level::Warn => Level::WARN,
        log::Level::Info => Level::INFO,
        log::Level::Debug => Level::DEBUG,
        log::Level::Trace => Level::TRACE,
    }
}

fn log_level(level: &Level) -> log::Level {
    match *level {
        Level::ERROR => log::Level::Error,
        Level::WARN => log::Level::Warn,
        Level::INFO => log::Level::Info,
        Level::DEBUG => log::Level::Debug,
        Level::TRACE => log::Level::Trace,
    }
}

fn is_certificate_event(target: &str) -> bool {
    target == "cortexkit_tls" || target.starts_with("cortexkit_tls::")
}

fn event_target(target: &str) -> Cow<'_, str> {
    if is_certificate_event(target) {
        // The certificate logger used one target for all its events, so the
        // same RUST_LOG directives still match when the event has a subtarget.
        Cow::Borrowed("cortexkit_tls")
    } else {
        canonical_slog_target(target)
    }
}

pub(super) struct ProcessLogger {
    filter: env_logger::Logger,
    sink: TeeWriter,
}

impl ProcessLogger {
    fn line(&self, level: &Level, target: &str, message: &str, fields: &[(String, String)]) {
        let line = render_line(SystemTime::now(), level, target, message, fields);
        self.sink.record(line.as_bytes(), &LOG_WRITE_HEALTH);
    }
}

impl log::Log for ProcessLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.filter.enabled(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        // Keep env_logger's target/level filtering and its optional message regex.
        if self.filter.matches(record) {
            let message = record
                .args()
                .as_str()
                .map_or_else(|| Cow::Owned(record.args().to_string()), Cow::Borrowed);
            self.line(
                &tracing_level(record.level()),
                record.target(),
                &message,
                &[],
            );
        }
    }

    fn flush(&self) {}
}

pub(super) fn install(sink: TeeWriter) {
    static LOGGER: OnceLock<ProcessLogger> = OnceLock::new();
    let logger = LOGGER.get_or_init(|| ProcessLogger {
        filter: env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .build(),
        sink,
    });
    log::set_logger(logger).expect("install the AFT process logger once");
    log::set_max_level(logger.filter.filter());
    let _ = tracing::subscriber::set_global_default(EventSubscriber {
        logger: Some(logger),
    });
}

/// Only events are observed. The session belongs to the handler thread, not
/// to the span a library happens to enter while serving it.
#[derive(Default)]
pub(super) struct EventSubscriber {
    logger: Option<&'static ProcessLogger>,
}

impl tracing::Subscriber for EventSubscriber {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.enabled(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        if !metadata.is_event() {
            return false;
        }
        let target = metadata.target();
        // Certificate discovery historically logged at INFO and above even
        // with a verbose RUST_LOG setting.
        if is_certificate_event(target) && *metadata.level() > Level::INFO {
            return false;
        }
        self.logger.is_none_or(|logger| {
            logger.enabled(
                &log::Metadata::builder()
                    .level(log_level(metadata.level()))
                    .target(&event_target(target))
                    .build(),
            )
        })
    }

    fn event(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        let level = log_level(metadata.level());
        let emit = |scratch: &mut EventScratch| {
            scratch.message.clear();
            let mut visitor = EventVisitor { scratch, len: 0 };
            event.record(&mut visitor);
            let fields = &mut visitor.scratch.fields[..visitor.len];
            let message = &visitor.scratch.message;
            #[cfg(any(test, feature = "test-support"))]
            if super::capture_active() {
                let mut line = message.clone();
                for (key, value) in &*fields {
                    let _ = write!(line, " {key}={value}");
                }
                super::capture_log_line(level, &line);
            }
            if let Some(logger) = self.logger {
                let target = event_target(metadata.target());
                if logger.filter.matches(
                    &log::Record::builder()
                        .level(level)
                        .target(&target)
                        .args(format_args!("{message}"))
                        .build(),
                ) {
                    for (_, value) in fields.iter_mut() {
                        if let Cow::Owned(masked) = redact_before_escaping(value) {
                            *value = masked;
                        }
                    }
                    logger.line(metadata.level(), &target, message, fields);
                }
            }
        };
        if EVENT_SCRATCH
            .try_with(|slot| {
                if let Ok(mut scratch) = slot.try_borrow_mut() {
                    emit(&mut scratch);
                } else {
                    emit(&mut EventScratch::default());
                }
            })
            .is_err()
        {
            emit(&mut EventScratch::default());
        }
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

thread_local! {
    static EVENT_SCRATCH: RefCell<EventScratch> = const { RefCell::new(EventScratch {
        message: String::new(), fields: Vec::new(),
    }) };
}

#[derive(Default)]
struct EventScratch {
    message: String,
    fields: Vec<(String, String)>,
}

struct EventVisitor<'a> {
    scratch: &'a mut EventScratch,
    len: usize,
}

impl EventVisitor<'_> {
    fn value(&mut self, field: &Field) -> &mut String {
        if field.name() == "message" {
            return &mut self.scratch.message;
        }
        // The shared renderer takes owned String pairs. Reuse their buffers
        // across events, and pass only the slots filled by this event.
        if self.len == self.scratch.fields.len() {
            self.scratch.fields.push((String::new(), String::new()));
        }
        let (key, value) = &mut self.scratch.fields[self.len];
        self.len += 1;
        key.clear();
        key.push_str(field.name());
        value.clear();
        value
    }
}

impl Visit for EventVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.value(field).push_str(value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let _ = write!(self.value(field), "{value}");
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = write!(self.value(field), "{value:?}");
    }
}
