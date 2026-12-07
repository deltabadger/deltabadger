//! Binance counts request weight per IP, and behind a shared egress every install on it spends from one budget. Each
//! answer says how much of the current minute the whole IP has used (`x-mbx-used-weight-1m`; an IP-limited `/sapi`
//! endpoint its own `x-sapi-used-ip-weight-1m`), so a process needs no word from the others: it reads the total off its
//! own answers. Past 60 % of a minute its imports (ledger syncs, repairs, history sweeps) wait for the next one, which
//! leaves the rest to orders and the engine's reads; those are never held. An install alone on its IP sees only its own
//! usage, and below the mark nothing waits.
//!
//! After a 429 or a 418 nothing at all goes to the host until `Retry-After`: an IP that keeps asking is banned, for
//! every account behind it.
use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// What a refused request's failure starts with.
pub const REFUSED: &str = "Binance: request weight limit reached; not sent";

/// `/api`'s weight a minute per IP (exchangeInfo `rateLimits`, Binance and Binance.US alike).
const API_LIMIT: u32 = 6000;
/// An IP-limited `/sapi` endpoint's own weight a minute.
const SAPI_LIMIT: u32 = 12000;
const API_HEADER: &str = "x-mbx-used-weight-1m";
const SAPI_HEADER: &str = "x-sapi-used-ip-weight-1m";

/// The share of a minute's weight imports may use, in percent.
const IMPORT_MARK: u32 = 60;
/// How far past the minute a waiting import resumes, so the installs behind one IP do not all return in its first second.
const SPREAD_MS: i64 = 20_000;

struct Bucket { minute: i64, used: u32 }

#[derive(Default)]
struct State { quiet_until: Option<DateTime<Utc>>, buckets: HashMap<String, Bucket> }

/// One Binance host's standing in this process.
#[derive(Default)]
pub struct Gate { state: Mutex<State> }

/// The process's gate for a host (`base`: scheme and host, as `HttpRequest::base`).
pub fn of(base: &str) -> Arc<Gate> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
    GATES.get_or_init(Default::default).lock().expect("the gates").entry(base.to_string()).or_default().clone()
}

/// A refusal's text: `REFUSED` and the moment the request could go.
pub fn refused(until: DateTime<Utc>) -> String { format!("{REFUSED} before {}", until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)) }

/// The budget a path spends from, its limit and the header that reports it.
fn bucket(path: &str) -> (&str, u32, &'static str) {
    if path.starts_with("/sapi/") { (path, SAPI_LIMIT, SAPI_HEADER) } else { ("api", API_LIMIT, API_HEADER) }
}

/// What an answer's headers say: the usage of `path`'s budget, and its `Retry-After` in seconds.
pub fn read_headers(path: &str, header: &dyn Fn(&str) -> Option<String>) -> (Option<u32>, Option<u64>) {
    (header(bucket(path).2).and_then(|v| v.trim().parse().ok()), header("retry-after").and_then(|v| v.trim().parse().ok()))
}

impl Gate {
    pub fn new() -> Self { Self::default() }

    /// The failure of a request that may not go now, for a transport about to send: after a 429 or a 418 nothing goes to
    /// the host until its Retry-After, whoever asks. Refused, never held here: a signed request carries its timestamp.
    pub fn refusal(&self, now: DateTime<Utc>) -> Option<super::http::TransportError> {
        self.quiet(now).map(|until| super::http::TransportError::NotSent(refused(until)))
    }

    /// `observe`, off an answer as reqwest holds it.
    pub fn observe_response(&self, path: &str, resp: &reqwest::Response, now: DateTime<Utc>) {
        let (used, retry_after) = read_headers(path, &|name| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string));
        self.observe(path, resp.status().as_u16(), used, retry_after, now);
    }

    /// An answer to a request for `path`, read at `now`: the usage it reports, and on a 429 or 418 the quiet period it
    /// starts (its `Retry-After`, else a minute for a 429 and two for a 418, Binance's shortest ban). A quiet period
    /// never shortens. The count is kept by this process's own clock, so a clock apart from Binance's cannot switch the
    /// mark off; an answer that crosses the minute on its way can hold imports one minute longer, nothing else.
    pub fn observe(&self, path: &str, status: u16, used: Option<u32>, retry_after: Option<u64>, now: DateTime<Utc>) {
        let mut s = self.state.lock().expect("the gate");
        if let Some(used) = used {
            // Answers arrive out of order: a later minute replaces an earlier one, and within a minute the highest count stands.
            let minute = now.timestamp().div_euclid(60);
            let b = s.buckets.entry(bucket(path).0.to_string()).or_insert(Bucket { minute, used });
            if minute > b.minute || (minute == b.minute && used > b.used) { *b = Bucket { minute, used }; }
        }
        if matches!(status, 429 | 418) {
            let secs = retry_after.unwrap_or(if status == 418 { 120 } else { 60 }).min(3 * 24 * 3600) as i64;
            let until = now + Duration::seconds(secs);
            if s.quiet_until.is_none_or(|q| q < until) { s.quiet_until = Some(until); }
        }
    }

    /// The moment before which nothing may go to this host, while it is still ahead.
    // ponytail: the wall clock. A clock stepped forward ends a quiet period early; the next 429 starts another.
    // A monotonic deadline if that is ever seen.
    pub fn quiet(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.state.lock().expect("the gate").quiet_until.filter(|until| *until > now)
    }

    /// When an import's request for `path` may go; None: now. In a quiet period that is its end; past the mark in the
    /// current minute, the next minute and a second (the clocks differ); each with the spread.
    // ponytail: one hard mark, no ramp. The weight in flight at the crossing grows with the installs behind the IP; with
    // hundreds of them, make the delay grow with the observed usage instead.
    pub fn resume(&self, path: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let s = self.state.lock().expect("the gate");
        let spread = || Duration::milliseconds(rand::thread_rng().gen_range(0..=SPREAD_MS));
        if let Some(until) = s.quiet_until.filter(|until| *until > now) { return Some(until + spread()); }
        let (name, limit, _) = bucket(path);
        let minute = now.timestamp().div_euclid(60);
        let full = s.buckets.get(name).is_some_and(|b| b.minute == minute && b.used >= limit / 100 * IMPORT_MARK);
        full.then(|| DateTime::from_timestamp((minute + 1) * 60 + 1, 0).expect("a minute") + spread())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> { DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap() }

    #[test]
    fn imports_stop_at_the_mark_until_the_next_minute() {
        let g = Gate::new();
        g.observe("/api/v3/account", 200, Some(3599), None, at(10));
        assert_eq!(g.resume("/api/v3/myTrades", at(10)), None);
        g.observe("/api/v3/account", 200, Some(3600), None, at(10));
        // at(0) is second 0 of its minute: an import resumes a second into the next, within 20 s more.
        let later = g.resume("/api/v3/myTrades", at(10)).unwrap();
        assert!(later >= at(61) && later <= at(81), "{later}");
        // Nothing else is held by the count: no request is refused for it.
        assert_eq!(g.quiet(at(10)), None);
    }

    #[test]
    fn an_earlier_minute_says_nothing() {
        let g = Gate::new();
        g.observe("/api/v3/account", 200, Some(6000), None, at(59));
        assert!(g.resume("/api/v3/myTrades", at(59)).is_some());
        assert_eq!(g.resume("/api/v3/myTrades", at(60)), None);
    }

    #[test]
    fn the_host_is_quiet_after_a_429_or_a_418() {
        let g = Gate::new();
        assert_eq!(g.quiet(at(0)), None);
        g.observe("/api/v3/myTrades", 429, Some(6100), Some(30), at(0));
        assert_eq!(g.quiet(at(29)), Some(at(30)));
        assert_eq!(g.quiet(at(30)), None);
        // Every budget's imports wait for it, and a transport refuses whatever is asked.
        assert!(g.resume("/sapi/v1/capital/deposit/hisrec", at(5)).unwrap() >= at(30));
        assert!(matches!(g.refusal(at(5)), Some(crate::venue::http::TransportError::NotSent(m)) if m.starts_with(REFUSED)));
        assert!(g.refusal(at(30)).is_none());
        // A shorter word later does not shorten it; no header is a minute for a 429 and two for a 418.
        g.observe("/api/v3/myTrades", 429, None, Some(1), at(10));
        assert_eq!(g.quiet(at(29)), Some(at(30)));
        // An answer that arrives late does not lower the minute's count.
        let late = Gate::new();
        late.observe("/api/v3/account", 200, Some(3700), None, at(5));
        late.observe("/api/v3/account", 200, Some(3500), None, at(6));
        assert!(late.resume("/api/v3/myTrades", at(6)).is_some());
        // Nor does an answer read in an earlier minute replace a newer minute's count.
        late.observe("/api/v3/account", 200, Some(40), None, at(61));
        late.observe("/api/v3/account", 200, Some(6000), None, at(59));
        assert_eq!(late.resume("/api/v3/myTrades", at(61)), None);
        let (a, b) = (Gate::new(), Gate::new());
        a.observe("/api/v3/order", 429, None, None, at(0));
        b.observe("/api/v3/order", 418, None, None, at(0));
        assert_eq!((a.quiet(at(1)), b.quiet(at(1))), (Some(at(60)), Some(at(120))));
        // Any other failure starts none.
        let c = Gate::new();
        c.observe("/api/v3/order", 400, None, Some(30), at(0));
        assert_eq!(c.quiet(at(1)), None);
    }

    #[test]
    fn each_sapi_endpoint_has_its_own_budget() {
        let g = Gate::new();
        g.observe("/sapi/v1/simple-earn/flexible/history/rewardsRecord", 200, Some(7199), None, at(0));
        assert!(g.resume("/sapi/v1/simple-earn/flexible/history/rewardsRecord", at(1)).is_none(), "12,000 a minute: 60 % is 7,200");
        g.observe("/sapi/v1/simple-earn/flexible/history/rewardsRecord", 200, Some(7200), None, at(0));
        assert!(g.resume("/sapi/v1/simple-earn/flexible/history/rewardsRecord", at(1)).is_some());
        assert_eq!(g.resume("/sapi/v1/capital/deposit/hisrec", at(1)), None);
        assert_eq!(g.resume("/api/v3/myTrades", at(1)), None);
        let header = |name: &str| match name { "x-sapi-used-ip-weight-1m" => Some("150".to_string()), "x-mbx-used-weight-1m" => Some("7".into()), "retry-after" => Some(" 12 ".into()), _ => None };
        assert_eq!(read_headers("/sapi/v1/asset/dribblet", &header), (Some(150), Some(12)));
        assert_eq!(read_headers("/api/v3/ping", &header), (Some(7), Some(12)));
        assert_eq!(read_headers("/api/v3/ping", &|_| None), (None, None));
    }

    /// Two installs behind one IP, each importing as fast as its own pacing allows (a trade list every 300 ms, 20 weight):
    /// together they would ask 8,000 a minute. Each sees the IP's total only on its own answers.
    #[test]
    fn two_installs_on_one_ip_stay_under_the_limit() {
        let gates = [Gate::new(), Gate::new()];
        let mut next = [at(0), at(0) + Duration::milliseconds(150)];
        let (mut minute, mut used, mut peak, mut sent) = (0i64, 0u32, 0u32, 0u32);
        let mut now = at(0);
        while now < at(300) {
            for i in 0..2 {
                if next[i] > now { continue; }
                if let Some(later) = gates[i].resume("/api/v3/myTrades", now) { next[i] = later; continue; }
                let m = now.timestamp().div_euclid(60);
                if m != minute { (minute, used) = (m, 0); }
                used += 20;
                (peak, sent) = (peak.max(used), sent + 1);
                gates[i].observe("/api/v3/myTrades", 200, Some(used), None, now);
                next[i] = now + Duration::milliseconds(300);
            }
            now += Duration::milliseconds(50);
        }
        assert!(peak <= 3600 + 20, "the IP's busiest minute: {peak}");
        assert!(sent > 600, "and the imports go on every minute: {sent}");
    }
}
