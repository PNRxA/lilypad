//! Allowances per address, with bounded memory.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Addresses remembered at a time.
const REMEMBERED: usize = 20_000;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An address as far as limits go: an IPv6 customer has a whole /64.
pub fn customer(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
        }
        v4 => v4,
    }
}

/// The network around it: what one customer of a provider can have at most, or a small provider.
pub fn network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let [a, b, c, ..] = v6.segments();
            Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0).into()
        }
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            [a, b, c, 0].into()
        }
    }
}

/// So many at once, and one more every so often.
#[derive(Clone, Copy, Debug)]
pub struct Rate {
    pub burst: u32,
    pub every: Duration,
}

/// Counts attempts per address.
pub struct Meter {
    rate: Rate,
    /// When each address has its full allowance again.
    full_at: Mutex<HashMap<IpAddr, Instant>>,
}

impl Meter {
    pub fn new(rate: Rate) -> Meter {
        Meter { rate, full_at: Mutex::default() }
    }

    /// Is there anything left?
    pub fn allows(&self, ip: IpAddr) -> bool {
        let limit = Instant::now() + self.rate.every * (self.rate.burst - 1);
        lock(&self.full_at).get(&customer(ip)).is_none_or(|t| *t <= limit)
    }

    /// Nothing taken lately. If there are too many addresses to tell, nobody is.
    pub fn is_untouched(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut all = lock(&self.full_at);
        if all.len() >= REMEMBERED {
            all.retain(|_, t| *t > now);
        }
        all.get(&customer(ip)).map_or(all.len() < REMEMBERED, |t| *t <= now)
    }

    /// Takes one, if there is one left.
    pub fn take(&self, ip: IpAddr) -> bool {
        let allowed = self.allows(ip);
        if allowed {
            let now = Instant::now();
            let mut all = lock(&self.full_at);
            if all.len() >= REMEMBERED {
                all.retain(|_, t| *t > now);
            }
            // With that many addresses at work, counting each is no longer what helps.
            if all.len() < REMEMBERED || all.contains_key(&customer(ip)) {
                let t = all.entry(customer(ip)).or_insert(now);
                *t = (*t).max(now) + self.rate.every;
            }
        }
        allowed
    }
}

/// Counts what is open per address, and in total.
#[derive(Clone)]
pub struct Slots(Arc<SlotsInner>);

struct SlotsInner {
    total: usize,
    each: usize,
    open: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

impl Slots {
    pub fn new(total: usize, each: usize) -> Slots {
        Slots(Arc::new(SlotsInner { total, each, open: Mutex::default() }))
    }

    pub fn take(&self, ip: IpAddr) -> Option<Slot> {
        let ip = customer(ip);
        let mut open = lock(&self.0.open);
        if open.0 >= self.0.total || open.1.get(&ip).is_some_and(|n| *n >= self.0.each) {
            return None;
        }
        open.0 += 1;
        *open.1.entry(ip).or_default() += 1;
        Some(Slot { slots: self.clone(), ip })
    }

    pub fn is_full(&self) -> bool {
        lock(&self.0.open).0 >= self.0.total
    }
}

/// Taken until dropped.
pub struct Slot {
    slots: Slots,
    ip: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.slots.0.open);
        open.0 -= 1;
        if let Some(n) = open.1.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                open.1.remove(&self.ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meters() {
        // Slow enough that a busy computer does not earn a second one while it sleeps.
        let m = Meter::new(Rate { burst: 3, every: Duration::from_secs(1) });
        let (a, b) = ("2001:db8:1:2::1".parse().unwrap(), "2001:db8:1:2:3::1".parse().unwrap());
        assert_eq!((0..6).filter(|i| m.take(if i % 2 == 0 { a } else { b })).count(), 3);
        assert!(m.take("192.0.2.1".parse().unwrap()));
        std::thread::sleep(Duration::from_millis(1050));
        assert!(m.take(a) && !m.take(a));
    }

    #[test]
    fn too_many_addresses_to_tell_apart() {
        let m = Meter::new(Rate { burst: 1, every: Duration::from_secs(3600) });
        let ip = |n: usize| IpAddr::from([10, (n >> 16) as u8, (n >> 8) as u8, n as u8]);
        assert!((0..REMEMBERED - 1).all(|n| m.take(ip(n))));
        assert!(!m.is_untouched(ip(0)) && m.is_untouched(ip(REMEMBERED)));
        m.take(ip(REMEMBERED - 1));
        assert!(!m.is_untouched(ip(REMEMBERED)));
    }

    #[test]
    fn slots() {
        let s = Slots::new(3, 2);
        let ip = |s: &str| s.parse().unwrap();
        let (a, _b) = (s.take(ip("192.0.2.1")).unwrap(), s.take(ip("::ffff:192.0.2.1")).unwrap());
        assert!(s.take(ip("192.0.2.1")).is_none());
        let _c = s.take(ip("192.0.2.2")).unwrap();
        assert!(s.is_full() && s.take(ip("192.0.2.3")).is_none());
        drop(a);
        assert!(s.take(ip("192.0.2.1")).is_some());
    }
}
