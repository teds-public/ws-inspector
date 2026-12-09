/// Impairment for one direction of a tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DirParams {
    pub delay_ms: u64,
    /// Extra delay drawn uniformly from `0..=jitter_ms`; never reorders bytes.
    pub jitter_ms: u64,
    /// 0 means unlimited.
    pub rate_kbit: u64,
    /// Chance, in percent, that a chunk is "lost" and waits a retransmission timeout.
    pub loss_pct: f64,
}

impl DirParams {
    pub fn bytes_per_sec(&self) -> Option<u64> {
        (self.rate_kbit > 0).then(|| self.rate_kbit * 1000 / 8)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NetConfig {
    /// Turns delay, jitter, bandwidth and loss on or off. Stall and cut work regardless.
    pub enabled: bool,
    pub up: DirParams,
    pub down: DirParams,
    /// `host` or `host:port`; a host also matches its subdomains. Empty targets every tunnel.
    pub hosts: Vec<String>,
}

impl NetConfig {
    pub fn targets(&self, host: &str, port: u16) -> bool {
        self.hosts.is_empty() || self.hosts.iter().any(|p| host_matches(p, host, port))
    }
}

fn host_matches(pattern: &str, host: &str, port: u16) -> bool {
    let pattern = pattern.trim();
    let (want_host, want_port) = match pattern.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !h.contains(':') => match p.parse::<u16>() {
            Ok(p) => (h, Some(p)),
            Err(_) => (pattern, None),
        },
        _ => (pattern, None),
    };
    if want_port.is_some_and(|p| p != port) {
        return false;
    }
    let host = host.to_ascii_lowercase();
    let want = want_host.to_ascii_lowercase();
    host == want || host.ends_with(&format!(".{want}"))
}

pub struct Preset {
    pub name: &'static str,
    pub up: DirParams,
    pub down: DirParams,
}

const fn params(delay_ms: u64, jitter_ms: u64, rate_kbit: u64, loss_pct: f64) -> DirParams {
    DirParams {
        delay_ms,
        jitter_ms,
        rate_kbit,
        loss_pct,
    }
}

pub const PRESETS: [Preset; 5] = [
    Preset {
        name: "Flaky Wi-Fi",
        up: params(20, 150, 0, 3.0),
        down: params(20, 150, 0, 3.0),
    },
    Preset {
        name: "4G",
        up: params(35, 10, 3_000, 0.0),
        down: params(35, 10, 9_000, 0.0),
    },
    Preset {
        name: "3G",
        up: params(100, 30, 750, 0.0),
        down: params(100, 30, 1_600, 0.0),
    },
    Preset {
        name: "Ping 300ms",
        up: params(150, 0, 0, 0.0),
        down: params(150, 0, 0, 0.0),
    },
    Preset {
        name: "Loss 5%",
        up: params(0, 0, 0, 5.0),
        down: params(0, 0, 0, 5.0),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_filter() {
        let cfg = NetConfig {
            hosts: vec!["example.com".into(), "localhost:8080".into()],
            ..Default::default()
        };
        assert!(cfg.targets("example.com", 443));
        assert!(cfg.targets("ws.Example.com", 443));
        assert!(!cfg.targets("notexample.com", 443));
        assert!(cfg.targets("localhost", 8080));
        assert!(!cfg.targets("localhost", 8081));
        assert!(NetConfig::default().targets("anything", 1));
    }
}
