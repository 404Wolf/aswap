use super::*;

fn k(name: &str) -> KindId {
    KindId::new(name).unwrap()
}
fn ms(n: u64) -> MonoTime {
    MonoTime::from_millis(n)
}
fn spacing(ms_each: u64) -> Spacing {
    Spacing {
        default: Duration::from_millis(ms_each),
        per_kind: BTreeMap::new(),
    }
}
fn runs(grants: &[Grant<u32>]) -> Vec<u32> {
    grants.iter().map(|g| g.run).collect()
}

#[test]
fn grants_are_spaced_by_the_interval() {
    let s = spacing(200);
    let mut gate = Gate::new();
    for n in 1..=3 {
        gate.request(n, k("fake"), Class::BlockedNow, When::Now);
    }
    assert_eq!(runs(&gate.poll(ms(0), &s)), [1]);
    assert_eq!(runs(&gate.poll(ms(199), &s)), Vec::<u32>::new());
    assert_eq!(gate.next_due(ms(199), &s), Some(ms(200)));
    assert_eq!(runs(&gate.poll(ms(200), &s)), [2]);
    // A late poll grants one, spaced from the actual grant.
    assert_eq!(runs(&gate.poll(ms(1_000), &s)), [3]);
    assert!(gate.is_empty());
    assert_eq!(gate.next_due(ms(1_000), &s), None);
    gate.request(4, k("fake"), Class::Busy, When::AtIdle);
    assert!(gate.poll(ms(1_100), &s).is_empty());
    let g = gate.poll(ms(1_200), &s);
    assert_eq!(runs(&g), [4]);
    assert_eq!(g[0].deadline, ms(1_200).after(AT_IDLE_DEADLINE));
}

#[test]
fn priority_classes_then_fifo() {
    let s = spacing(0);
    let mut gate = Gate::new();
    gate.request(1, k("fake"), Class::Busy, When::AtIdle);
    gate.request(2, k("fake"), Class::Idle, When::Now);
    gate.request(3, k("fake"), Class::BlockedNow, When::Now);
    gate.request(4, k("fake"), Class::Idle, When::Now);
    gate.request(5, k("fake"), Class::BlockedNow, When::Now);
    // Unspaced: everything at once, in priority order.
    assert_eq!(runs(&gate.poll(ms(0), &s)), [3, 5, 2, 4, 1]);
}

#[test]
fn becoming_blocked_jumps_to_the_blocked_class_tail() {
    let s = spacing(100);
    let mut gate = Gate::new();
    gate.request(1, k("fake"), Class::BlockedNow, When::Now);
    gate.request(2, k("fake"), Class::Busy, When::AtIdle);
    gate.request(3, k("fake"), Class::Busy, When::AtIdle);
    gate.request(4, k("fake"), Class::BlockedNow, When::Now);
    gate.request(3, k("fake"), Class::BlockedNow, When::Now);
    // A lower class never demotes a waiting run.
    gate.request(1, k("fake"), Class::Busy, When::AtIdle);
    let order: Vec<u32> = gate.places(ms(0), &s).iter().map(|p| p.run).collect();
    assert_eq!(order, [1, 4, 3, 2]);
    let g = gate.poll(ms(0), &s);
    assert_eq!(g[0].when, When::AtIdle, "when follows the latest request");
}

#[test]
fn kinds_are_spaced_in_their_own_lanes() {
    let mut s = spacing(1_000);
    s.per_kind.insert(k("quick"), Duration::ZERO);
    let mut gate = Gate::new();
    gate.request(1, k("slow"), Class::BlockedNow, When::Now);
    gate.request(2, k("slow"), Class::BlockedNow, When::Now);
    gate.request(3, k("other"), Class::Busy, When::AtIdle);
    gate.request(4, k("quick"), Class::Busy, When::AtIdle);
    gate.request(5, k("quick"), Class::Busy, When::AtIdle);
    // A waiting slow head holds only its own lane.
    assert_eq!(runs(&gate.poll(ms(0), &s)), [1, 3, 4, 5]);
    assert_eq!(runs(&gate.poll(ms(500), &s)), Vec::<u32>::new());
    assert_eq!(runs(&gate.poll(ms(1_000), &s)), [2]);
}

#[test]
fn places_show_position_and_eta_per_lane() {
    let s = spacing(5_000);
    let mut gate = Gate::new();
    for n in 1..=3 {
        gate.request(n, k("fake"), Class::Idle, When::Now);
    }
    gate.request(9, k("other"), Class::Idle, When::Now);
    assert_eq!(runs(&gate.poll(ms(10_000), &s)), [1, 9]);
    let places = gate.places(ms(11_000), &s);
    assert_eq!(
        places,
        vec![
            Place {
                run: 2,
                position: 1,
                eta: ms(15_000)
            },
            Place {
                run: 3,
                position: 2,
                eta: ms(20_000)
            },
        ]
    );
    assert!(gate.withdraw(&2));
    assert!(!gate.withdraw(&2));
    assert_eq!(gate.places(ms(11_000), &s)[0].position, 1);
    assert_eq!(gate.len(), 1);
}

#[test]
fn when_follows_class_and_proactivity() {
    assert_eq!(When::of(Class::BlockedNow, false), When::Now);
    assert_eq!(When::of(Class::Idle, false), When::Now);
    assert_eq!(When::of(Class::Busy, false), When::AtIdle);
    assert_eq!(When::of(Class::Idle, true), When::AtIdle);
    assert_eq!(When::Now.deadline(ms(0)), ms(60_000));
    assert_eq!(When::AtIdle.deadline(ms(0)), ms(600_000));
}

/// Property: with one kind, grants come out in (class, arrival) order and
/// no two grants are closer than the interval, whatever the poll times.
#[test]
fn property_spacing_and_order_hold_under_random_polls() {
    let mut seed: u64 = 0x1234_5678_9ABC_DEF1;
    let mut next = |n: u64| {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        seed.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    };
    for _ in 0..300 {
        let interval = [0, 1, 200, 5_000][next(4) as usize];
        let s = spacing(interval);
        let mut gate = Gate::new();
        let classes = [Class::BlockedNow, Class::Idle, Class::Busy];
        let mut expected: Vec<(Class, u32)> = Vec::new();
        let count = 1 + next(15) as u32;
        for n in 0..count {
            let c = classes[next(3) as usize];
            gate.request(n, k("fake"), c, When::of(c, false));
            expected.push((c, n));
        }
        expected.sort();
        let mut now = 0;
        let mut granted: Vec<(u64, u32)> = Vec::new();
        while !gate.is_empty() {
            now += next(3 * interval + 2);
            granted.extend(
                gate.poll(ms(now), &s)
                    .iter()
                    .map(|g| (g.at.as_millis(), g.run)),
            );
        }
        let order: Vec<u32> = granted.iter().map(|g| g.1).collect();
        assert_eq!(order, expected.iter().map(|e| e.1).collect::<Vec<_>>());
        for w in granted.windows(2) {
            assert!(w[1].0 - w[0].0 >= interval, "{granted:?} at {interval}");
        }
    }
}
