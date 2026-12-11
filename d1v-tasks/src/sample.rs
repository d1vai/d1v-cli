//! Pure parsers for the resource sampler: `ps -axo pid=,pgid=,rss=,%cpu=` and
//! `lsof -nP -iTCP -sTCP:LISTEN -Fpn`.

use std::collections::{BTreeSet, HashMap};

/// One process as `ps` reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PsRow {
    pub pid: i32,
    pub pgid: i32,
    /// Resident memory in KiB, as `ps` prints it.
    pub rss_kib: u64,
    pub cpu: f32,
}

/// Resource use of one process group.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupUsage {
    pub rss: u64,
    pub cpu: f32,
    pub ports: Vec<u16>,
}

/// Parses `ps -axo pid=,pgid=,rss=,%cpu=`. Lines that do not parse are skipped.
pub fn parse_ps(out: &str) -> Vec<PsRow> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let pgid = fields.next()?.parse().ok()?;
            let rss_kib = fields.next()?.parse().ok()?;
            // Some locales print a decimal comma.
            let cpu = fields.next()?.replace(',', ".").parse().ok()?;
            Some(PsRow {
                pid,
                pgid,
                rss_kib,
                cpu,
            })
        })
        .collect()
}

/// Parses `lsof -nP -iTCP -sTCP:LISTEN -Fpn` into `(pid, port)` pairs.
pub fn parse_lsof(out: &str) -> Vec<(i32, u16)> {
    let mut pairs = Vec::new();
    let mut pid = None;
    for line in out.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => pid = value.parse().ok(),
            'n' => {
                if let (Some(pid), Some(port)) = (pid, listen_port(value)) {
                    pairs.push((pid, port));
                }
            }
            _ => {}
        }
    }
    pairs
}

/// The port of a listening address: `*:3000`, `127.0.0.1:3000`, `[::1]:3000`.
fn listen_port(name: &str) -> Option<u16> {
    // A connected socket reads `a:1->b:2`; a listener never does.
    if name.contains("->") {
        return None;
    }
    let (_, port) = name.rsplit_once(':')?;
    port.parse().ok().filter(|port| *port != 0)
}

/// Rounds a cpu percentage to one decimal, so tiny jitter is not a change.
pub fn round_cpu(cpu: f32) -> f32 {
    (cpu * 10.0).round() / 10.0
}

/// Sums memory and cpu, and collects listening ports, for each of `groups`.
pub fn aggregate(
    rows: &[PsRow],
    listeners: &[(i32, u16)],
    groups: &BTreeSet<i32>,
) -> HashMap<i32, GroupUsage> {
    let mut usage: HashMap<i32, GroupUsage> = groups
        .iter()
        .map(|pgid| (*pgid, GroupUsage::default()))
        .collect();
    let mut pid_group = HashMap::new();
    for row in rows {
        pid_group.insert(row.pid, row.pgid);
        if let Some(group) = usage.get_mut(&row.pgid) {
            group.rss += row.rss_kib * 1024;
            group.cpu += row.cpu;
        }
    }
    let mut ports: HashMap<i32, BTreeSet<u16>> = HashMap::new();
    for (pid, port) in listeners {
        if let Some(pgid) = pid_group.get(pid)
            && groups.contains(pgid)
        {
            ports.entry(*pgid).or_default().insert(*port);
        }
    }
    for (pgid, group) in usage.iter_mut() {
        group.cpu = round_cpu(group.cpu);
        group.ports = ports.remove(pgid).unwrap_or_default().into_iter().collect();
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = "    1     1  15696   0.1
  338   338  15664   0.6
 4100  4100   2048   1.5
 4101  4100   1024  10.25
 4102  4100    512   0,3
garbage line
 5000  5000    100   0.0
";

    const LSOF: &str = "p760
f13
n127.0.0.1:58630
f18
n127.0.0.1:54631
p4101
f11
n*:3000
f12
n[::1]:3001
f13
n127.0.0.1:3000
p4102
f5
n10.0.0.2:5173->10.0.0.3:443
p9999
f4
n*:8080
";

    #[test]
    fn parses_ps_rows() {
        let rows = parse_ps(PS);
        assert_eq!(rows.len(), 6);
        assert_eq!(
            rows[3],
            PsRow {
                pid: 4101,
                pgid: 4100,
                rss_kib: 1024,
                cpu: 10.25
            }
        );
        assert_eq!(rows[4].cpu, 0.3);
    }

    #[test]
    fn parses_lsof_listeners() {
        assert_eq!(
            parse_lsof(LSOF),
            vec![
                (760, 58630),
                (760, 54631),
                (4101, 3000),
                (4101, 3001),
                (4101, 3000),
                (9999, 8080)
            ]
        );
        assert_eq!(parse_lsof(""), vec![]);
    }

    #[test]
    fn aggregates_by_group() {
        let rows = parse_ps(PS);
        let listeners = parse_lsof(LSOF);
        let groups = BTreeSet::from([4100, 5000, 7777]);
        let usage = aggregate(&rows, &listeners, &groups);
        assert_eq!(
            usage[&4100],
            GroupUsage {
                rss: (2048 + 1024 + 512) * 1024,
                cpu: 12.1,
                ports: vec![3000, 3001],
            }
        );
        assert_eq!(usage[&5000].rss, 100 * 1024);
        assert!(usage[&5000].ports.is_empty());
        // A group that has vanished reads as zero.
        assert_eq!(usage[&7777], GroupUsage::default());
        assert!(!usage.contains_key(&338));
    }

    #[test]
    fn rounds_cpu() {
        assert_eq!(round_cpu(1.04), 1.0);
        assert_eq!(round_cpu(1.06), 1.1);
    }
}
