//! How much memory the server may count on, for the defaults of its limits.

/// The machine's memory in bytes, or the container's limit if that is lower.
/// None where the system does not tell.
pub fn memory() -> Option<usize> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    smaller(read("/proc/meminfo").as_deref(),
        read("/sys/fs/cgroup/memory.max").or_else(|| read("/sys/fs/cgroup/memory/memory.limit_in_bytes")).as_deref())
}

/// How much of it nobody uses now, in bytes. What the system has only cached
/// counts as unused.
pub fn unused() -> Option<usize> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let machine = field(&read("/proc/meminfo")?, "MemAvailable:")?.saturating_mul(1024);
    let old = "/sys/fs/cgroup/memory";
    let (limit, used, parts) = match read("/sys/fs/cgroup/memory.max") {
        Some(limit) => (Some(limit), read("/sys/fs/cgroup/memory.current"), read("/sys/fs/cgroup/memory.stat")),
        None => (read(&format!("{}/memory.limit_in_bytes", old)), read(&format!("{}/memory.usage_in_bytes", old)), read(&format!("{}/memory.stat", old))),
    };
    Some(machine.min(spare(limit.as_deref(), used.as_deref(), parts.as_deref())))
}

/// The number behind a name at the start of a line.
fn field(text: &str, name: &str) -> Option<usize> {
    text.lines().find_map(|l| l.strip_prefix(name)).and_then(|l| l.split_whitespace().next()).and_then(|n| n.parse::<usize>().ok())
}

/// What a control group has left, from the texts of its limit, its use and the
/// parts of that. Without a limit that is any amount.
fn spare(limit: Option<&str>, used: Option<&str>, parts: Option<&str>) -> usize {
    let number = |text: Option<&str>| text.and_then(|t| t.trim().parse::<usize>().ok());
    let (Some(limit), Some(used)) = (number(limit), number(used)) else { return usize::MAX; };
    let cached = parts.map_or(0, |t| ["inactive_file ", "active_file "].iter().fold(0usize, |n, name| n.saturating_add(field(t, name).unwrap_or(0))));
    limit.saturating_sub(used.saturating_sub(cached))
}

/// So much always stays free for others.
const FREE: usize = 256 * 1024 * 1024;
/// It isn't worth it for less.
const LEAST: usize = 16 * 1024 * 1024;

/// How many bytes of pages may be kept that have left the buffer pool, where
/// `unused` bytes are free, `held` are kept already and the data files have
/// `data`. Three quarters of what is there, so that others who need memory find
/// some until this is asked again. None while the system's cache has room for
/// the files, with as much again to spare: it does the same then.
pub fn kept_budget(unused: usize, held: usize, data: u64) -> usize {
    let room = unused.saturating_add(held);
    let data = usize::try_from(data).unwrap_or(usize::MAX);
    // Once something is kept, that takes a little more to change.
    if data <= if held > 0 { room / 8 * 3 } else { room / 2 } { return 0; }
    let most = (room / 4 * 3).min(room.saturating_sub(FREE));
    if most < LEAST { 0 } else { most }
}

/// From the text of `/proc/meminfo` and of the control group's limit, which
/// is `max` or a huge number when there is none.
pub fn smaller(meminfo: Option<&str>, group: Option<&str>) -> Option<usize> {
    let machine = meminfo.and_then(|text| text.lines().find_map(|l| l.strip_prefix("MemTotal:")))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|kb| kb.parse::<usize>().ok())
        .map(|kb| kb.saturating_mul(1024));
    let limit = group.and_then(|text| text.trim().parse::<usize>().ok()).filter(|n| *n > 0);
    match (machine, limit) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, None) => a,
        // Without the machine's size a limit can't be told from "none".
        (None, Some(_)) => None,
    }
}

/// The default budget for the images of all databases, and that for private
/// write sets: an eighth of the memory each, at least 256 MB.
pub fn image_budget(memory: Option<usize>) -> usize {
    memory.map_or(0, |n| n / 8).max(256 * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_unused() {
        assert!(field("MemFree: 7 kB\nMemAvailable:    12 kB\n", "MemAvailable:") == Some(12));
        assert!(field("MemFree: 7 kB\n", "MemAvailable:").is_none());
        assert!(spare(Some("max\n"), Some("100\n"), None) == usize::MAX && spare(None, None, None) == usize::MAX);
        let parts = "anon 5\ninactive_file 30\nactive_file 20\n";
        assert!(spare(Some("1000\n"), Some("400\n"), Some(parts)) == 650);
        assert!(spare(Some("1000"), Some("400"), None) == 600 && spare(Some("100"), Some("400"), Some(parts)) == 0);
    }

    #[test]
    fn budget_for_pages() {
        const GB: usize = 1 << 30;
        // It fits.
        assert!(kept_budget(8 * GB, 0, 4 << 30) == 0);
        assert!(kept_budget(8 * GB, 0, 5 << 30) == 6 * GB);
        // The same machine a moment later.
        assert!(kept_budget(2 * GB, 6 * GB, 5 << 30) == 6 * GB && kept_budget(2 * GB, 6 * GB, 4 << 30) == 6 * GB);
        // Others took 4 GB, or nearly all.
        assert!(kept_budget(0, 4 * GB, 13 << 30) == 3 * GB && kept_budget(0, GB / 4, 13 << 30) == 0);
        assert!(kept_budget(GB / 2, 0, 13 << 30) == GB / 4 && kept_budget(0, 0, 13 << 30) == 0);
        assert!(kept_budget(8 * GB, 6 * GB, 1 << 30) == 0);
    }

    #[test]
    fn limits() {
        let info = Some("MemTotal:       2048 kB\nMemFree: 1 kB\n");
        assert!(smaller(info, None) == Some(2097152));
        assert!(smaller(info, Some("max\n")) == Some(2097152));
        assert!(smaller(info, Some("1048576\n")) == Some(1048576));
        assert!(smaller(info, Some("9223372036854771712\n")) == Some(2097152));
        assert!(smaller(info, Some("0")) == Some(2097152));
        assert!(smaller(None, Some("1048576")) == None);
        assert!(smaller(Some("nonsense"), None) == None);
        assert!(image_budget(None) == 268435456);
        assert!(image_budget(Some(1 << 30)) == 268435456);
        assert!(image_budget(Some(32 << 30)) == 4 << 30);
    }
}
