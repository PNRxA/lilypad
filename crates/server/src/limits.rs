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

/// A network may have this many times as much as one address, so that a few customers of a provider do not take
/// it from each other, but nobody with a whole network gets everything.
pub const PER_NETWORK: usize = 4;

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

    /// The latest an allowance may be full again while there is still one left.
    fn limit(&self, now: Instant) -> Instant {
        now + self.rate.every * self.rate.burst.saturating_sub(1)
    }

    /// Is there anything left?
    pub fn allows(&self, ip: IpAddr) -> bool {
        let limit = self.limit(Instant::now());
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
        let ip = customer(ip);
        let mut all = lock(&self.full_at);
        let now = Instant::now();
        if all.get(&ip).is_some_and(|t| *t > self.limit(now)) {
            return false;
        }
        if all.len() >= REMEMBERED {
            all.retain(|_, t| *t > now);
        }
        // With that many addresses at work, counting each is no longer what helps, and refusing would lock
        // everybody out.
        if all.len() < REMEMBERED || all.contains_key(&ip) {
            let t = all.entry(ip).or_insert(now);
            *t = (*t).max(now) + self.rate.every;
        }
        true
    }
}

/// Counts what is open per address, per network, and in total.
#[derive(Clone)]
pub struct Slots(Arc<SlotsInner>);

struct SlotsInner {
    total: usize,
    each: usize,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    total: usize,
    customers: HashMap<IpAddr, usize>,
    networks: HashMap<IpAddr, usize>,
}

impl Slots {
    pub fn new(total: usize, each: usize) -> Slots {
        Slots(Arc::new(SlotsInner { total, each, open: Mutex::default() }))
    }

    pub fn take(&self, ip: IpAddr) -> Option<Slot> {
        let (customer, network) = (customer(ip), network(ip));
        let full =
            |open: &HashMap<_, usize>, ip, max: usize| open.get(&ip).is_some_and(|n: &usize| *n >= max);
        let mut open = lock(&self.0.open);
        if open.total >= self.0.total
            || full(&open.customers, customer, self.0.each)
            || full(&open.networks, network, self.0.each.saturating_mul(PER_NETWORK))
        {
            return None;
        }
        open.total += 1;
        *open.customers.entry(customer).or_default() += 1;
        *open.networks.entry(network).or_default() += 1;
        Some(Slot { slots: self.clone(), customer, network })
    }

    pub fn count(&self) -> usize {
        lock(&self.0.open).total
    }

    pub fn is_full(&self) -> bool {
        self.count() >= self.0.total
    }
}

/// Taken until dropped.
pub struct Slot {
    slots: Slots,
    customer: IpAddr,
    network: IpAddr,
}

fn release(open: &mut HashMap<IpAddr, usize>, ip: IpAddr) {
    if let Some(n) = open.get_mut(&ip) {
        *n -= 1;
        if *n == 0 {
            open.remove(&ip);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = lock(&self.slots.0.open);
        open.total -= 1;
        release(&mut open.customers, self.customer);
        release(&mut open.networks, self.network);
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
    fn meters_hold_when_many_take_at_once() {
        let m = Meter::new(Rate { burst: 50, every: Duration::from_secs(3600) });
        let taken = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let n = (0..100).filter(|_| m.take([192, 0, 2, 1].into())).count();
                    taken.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                });
            }
        });
        assert_eq!(taken.into_inner(), 50);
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

    #[test]
    fn slots_per_network() {
        let s = Slots::new(100, 2);
        let v6 = |n| IpAddr::from(Ipv6Addr::new(0x2001, 0xdb8, 7, n, 0, 0, 0, 1));
        let v4 = |n: u16| IpAddr::from([192, 0, 2, n as u8]);
        for ip in [&v4 as &dyn Fn(u16) -> IpAddr, &v6] {
            let mut open: Vec<_> = (0..20).filter_map(|n| s.take(ip(n))).collect();
            assert_eq!(open.len(), 2 * PER_NETWORK);
            open.pop();
            assert!(s.take(ip(99)).is_some());
        }
        assert!(s.take([192, 0, 3, 1].into()).is_some());
        assert_eq!(s.count(), 0);
        let open = lock(&s.0.open);
        assert!(open.customers.is_empty() && open.networks.is_empty());
    }
}
