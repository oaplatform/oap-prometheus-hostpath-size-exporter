//! The log: one line per record, `time=… level=… msg=… key=value …`, on stderr.

use std::fmt;
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::Timestamp;

use crate::textfmt::{duration, needs_quoting, quote};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }

    /// Parses the value of --loglevel.
    pub fn parse(name: &str) -> Option<Level> {
        match name.to_lowercase().as_str() {
            "debug" => Some(Level::Debug),
            "info" | "" => Some(Level::Info),
            "warn" | "warning" => Some(Level::Warn),
            "error" => Some(Level::Error),
            _ => None,
        }
    }
}

/// The text of an attribute, not quoted yet.
#[derive(Clone, Debug)]
pub struct Value(String);

impl Value {
    fn text(self) -> String {
        if needs_quoting(&self.0) {
            quote(&self.0)
        } else {
            self.0
        }
    }
}

macro_rules! value_from {
    ($($type:ty),*) => {$(
        impl From<$type> for Value {
            fn from(v: $type) -> Value {
                Value(v.to_string())
            }
        }
    )*};
}
value_from!(&str, &String, String, u16, u64);

impl From<Duration> for Value {
    fn from(v: Duration) -> Value {
        Value(duration(v))
    }
}

/// Writes records. Clones write to the same output.
#[derive(Clone)]
pub struct Logger {
    out: Arc<Mutex<Box<dyn Write + Send>>>,
    level: Level,
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Logger({:?})", self.level)
    }
}

impl Logger {
    pub fn new(out: impl Write + Send + 'static, level: Level) -> Logger {
        Logger {
            out: Arc::new(Mutex::new(Box::new(out))),
            level,
        }
    }

    pub fn log(&self, level: Level, message: &str, attrs: Vec<(&'static str, Value)>) {
        if level < self.level {
            return;
        }
        let mut line = format!(
            "time={:.3} level={} msg={}",
            Timestamp::now(),
            level.name(),
            Value::from(message).text()
        );
        for (key, value) in attrs {
            line.push_str(&format!(" {key}={}", value.text()));
        }
        line.push('\n');
        // There is nowhere to report that the log cannot be written.
        let _ = self
            .out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_all(line.as_bytes());
    }
}

/// `debug!(logger, "message", "key" => value, …)`
#[macro_export]
macro_rules! debug {
    ($($args:tt)*) => { $crate::log!(Debug, $($args)*) };
}

#[macro_export]
macro_rules! info {
    ($($args:tt)*) => { $crate::log!(Info, $($args)*) };
}

#[macro_export]
macro_rules! warn {
    ($($args:tt)*) => { $crate::log!(Warn, $($args)*) };
}

#[macro_export]
macro_rules! error {
    ($($args:tt)*) => { $crate::log!(Error, $($args)*) };
}

#[macro_export]
macro_rules! log {
    ($level:ident, $logger:expr, $message:expr $(, $key:expr => $value:expr)* $(,)?) => {
        $logger.log(
            $crate::log::Level::$level,
            $message,
            vec![$(($key, $crate::log::Value::from($value))),*],
        )
    };
}
