//! The binary allocates through jemalloc, configured to hand freed memory back: glibc's malloc keeps what a large
//! tracker walk frees.
#![cfg(unix)]

#[test]
fn the_binary_runs_on_jemalloc_with_the_built_in_settings() {
    // jemalloc prints its statistics at exit when asked to; another allocator ignores the variable. Linux builds replace
    // malloc itself, SQLite's included, and read MALLOC_CONF; elsewhere jemalloc keeps its prefix and the variable too.
    let ask = if cfg!(target_os = "linux") { "MALLOC_CONF" } else { "_RJEM_MALLOC_CONF" };
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_deltabadger")).env_clear().env(ask, "stats_print:true").output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("Begin jemalloc statistics"), "not on jemalloc: {said}");
    // The settings the build bakes in (.cargo/config.toml), each value whole (jemalloc's dirty default is 10000).
    let value = |option: &str| said.lines().find_map(|l| l.trim().strip_prefix(&format!("opt.{option}: "))?.split_whitespace().next());
    assert_eq!(value("narenas"), Some("2"));
    assert_eq!(value("dirty_decay_ms"), Some("1000"));
    assert_eq!(value("muzzy_decay_ms"), Some("0"));
    // Purges an idle engine's freed pages.
    #[cfg(target_os = "linux")]
    assert_eq!(value("background_thread"), Some("true"));
}
