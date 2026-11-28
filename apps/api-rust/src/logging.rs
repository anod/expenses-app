use tracing::level_filters::LevelFilter;

/// Maps the pino-style `LOG_LEVEL` names onto tracing levels. `fatal` has no
/// tracing counterpart and nothing logs at that level, so it silences output.
pub fn level_filter(level: &str) -> LevelFilter {
    match level {
        "fatal" => LevelFilter::OFF,
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => LevelFilter::INFO,
    }
}

/// Installs the global subscriber once. JSON lines outside development,
/// compact text in development, always on stdout like the Node service.
pub fn init(level: &str, node_env: &str) {
    let builder = tracing_subscriber::fmt()
        .with_max_level(level_filter(level))
        .with_writer(std::io::stdout);
    let result = if node_env == "development" {
        builder.compact().with_ansi(false).try_init()
    } else {
        builder.json().try_init()
    };
    // A subscriber installed earlier (tests, embedding) wins.
    drop(result);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_follow_pino_names() {
        assert_eq!(level_filter("fatal"), LevelFilter::OFF);
        assert_eq!(level_filter("error"), LevelFilter::ERROR);
        assert_eq!(level_filter("warn"), LevelFilter::WARN);
        assert_eq!(level_filter("info"), LevelFilter::INFO);
        assert_eq!(level_filter("debug"), LevelFilter::DEBUG);
        assert_eq!(level_filter("trace"), LevelFilter::TRACE);
    }
}
