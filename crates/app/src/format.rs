//! How sizes and dates read.

use gannet_core::counts::CAP;
use gannet_core::listing::{Listing, Stat};
use gannet_core::time::{Local, local};

/// Sizes in decimal units. Core has it, as its messages say sizes too.
pub use gannet_core::listing::size;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `14:03` today, `Nov 3 14:03` this year, `Nov 3 2024` before that.
pub fn date(seconds: i64, now: i64) -> String {
    date_parts(local(seconds), local(now))
}

fn date_parts(t: Local, now: Local) -> String {
    let month = MONTHS[(t.month as usize).clamp(1, 12) - 1];
    if t.year != now.year {
        format!("{month} {} {}", t.day, t.year)
    } else if t.month == now.month && t.day == now.day {
        format!("{:02}:{:02}", t.hour, t.minute)
    } else {
        format!("{month} {} {:02}:{:02}", t.day, t.hour, t.minute)
    }
}

pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", grouped(n), if n == 1 { one } else { many })
}

/// `12,345`.
fn grouped(n: usize) -> String {
    let mut digits = n.to_string();
    let mut i = digits.len() as isize - 3;
    while i > 0 {
        digits.insert(i as usize, ',');
        i -= 3;
    }
    digits
}

/// How many items a folder holds: `Empty`, `1 item`, `8 items`, or `10,000+ items` past the
/// most that's counted. With `more`, reading stopped first, so it's at least `n`: `3+ items`.
pub fn items(n: u32, more: bool) -> String {
    match n {
        n if n > CAP => format!("{}+ items", grouped(CAP as usize)),
        n if more => format!("{}+ items", grouped(n as usize)),
        0 => "Empty".into(),
        n => count(n as usize, "item", "items"),
    }
}

/// What a row's Size cell says, as the list shows it and a screen reader reads it: a file's
/// size, or how many items a folder holds, by the show-hidden setting. Empty until it's known,
/// and for good for a folder on a network place.
pub fn size_cell(l: &Listing, id: u32, show_hidden: bool) -> String {
    if l.kind(id).is_dirlike() {
        return l
            .items_more(id, show_hidden)
            .map(|(n, more)| items(n, more))
            .unwrap_or_default();
    }
    match l.stat(id) {
        Stat::Known { size: bytes, .. } => size(bytes),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> Local {
        Local {
            year,
            month,
            day,
            hour,
            minute,
            second: 0,
        }
    }

    #[test]
    fn dates_read_well() {
        let now = t(2026, 11, 3, 22, 0);
        assert_eq!(date_parts(t(2026, 11, 3, 14, 5), now), "14:05");
        assert_eq!(date_parts(t(2026, 3, 9, 8, 7), now), "Mar 9 08:07");
        assert_eq!(date_parts(t(2024, 12, 25, 8, 7), now), "Dec 25 2024");
    }

    #[test]
    fn counts_read_well() {
        assert_eq!(count(1, "item", "items"), "1 item");
        assert_eq!(count(100000, "item", "items"), "100,000 items");
        assert_eq!(count(1234567, "x", "xs"), "1,234,567 xs");
        assert_eq!(count(999, "x", "xs"), "999 xs");
    }

    #[test]
    fn folder_counts_read_well() {
        assert_eq!(items(0, false), "Empty");
        assert_eq!(items(1, false), "1 item");
        assert_eq!(items(8, false), "8 items");
        assert_eq!(items(1234, false), "1,234 items");
        assert_eq!(items(CAP, false), "10,000 items");
        assert_eq!(items(CAP + 1, false), "10,000+ items");
        // Reading stopped before the count of those that show was known.
        assert_eq!(items(3, true), "3+ items");
        assert_eq!(items(1, true), "1+ items");
        assert_eq!(items(0, true), "0+ items");
        assert_eq!(items(CAP + 1, true), "10,000+ items");
    }
}
