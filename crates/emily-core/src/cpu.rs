//! How many CPU cores the machine has, for sizing thread pools.

/// Cores worth running compute threads on. On Apple Silicon: the performance cores
/// (`hw.perflevel0.physicalcpu`), because a thread on an efficiency core slows every step of a
/// parallel job down. Elsewhere: the logical CPUs. Never zero.
pub fn compute_cores() -> usize {
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    performance_cores().unwrap_or(logical).max(1)
}

/// macOS: `hw.perflevel0.physicalcpu` (the fast cores; absent on Intel Macs). Read once and
/// remembered: it does not change while the app runs, and asking costs a process spawn.
#[cfg(target_os = "macos")]
fn performance_cores() -> Option<usize> {
    static CORES: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.perflevel0.physicalcpu"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        parse_core_count(&String::from_utf8_lossy(&out.stdout))
    })
}

#[cfg(not(target_os = "macos"))]
fn performance_cores() -> Option<usize> {
    None
}

/// A positive core count from `sysctl -n` output.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_core_count(text: &str) -> Option<usize> {
    text.trim().parse::<usize>().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_count_parsing() {
        assert_eq!(parse_core_count("6\n"), Some(6));
        assert_eq!(parse_core_count(" 12 "), Some(12));
        assert_eq!(parse_core_count("0"), None);
        assert_eq!(parse_core_count(""), None);
        assert_eq!(parse_core_count("sysctl: unknown oid"), None);
    }

    #[test]
    fn there_is_always_at_least_one_core() {
        assert!(compute_cores() >= 1);
    }
}
