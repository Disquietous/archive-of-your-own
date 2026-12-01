//! Library statistics for the Statistics screen: the library's size on
//! disk, how many works it holds, and per source its longest stories and
//! most prolific authors.
//!
//! Unlike the library facts these are not kept current behind the
//! library's back. They are calculated when the screen first asks, held
//! here for the rest of the run, and recalculated only when the reader
//! asks (or a different library is opened). The calculation is a fixed
//! list of steps so the screen can show which one is running.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use super::Storage;

/// How many entries each "top" list holds.
pub const TOP_COUNT: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StatisticsWork {
    /// The work's library row id.
    pub work_id: u64,
    pub title: String,
    /// The byline as the work carries it, names joined with ", ".
    pub authors: String,
    pub words: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StatisticsAuthor {
    pub name: String,
    /// Works by this author held in the library, at this source.
    pub works: u64,
    /// Their combined word count.
    pub words: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SourceStatistics {
    pub source: String,
    pub name: String,
    pub works: u64,
    pub longest_works: Vec<StatisticsWork>,
    pub authors_by_works: Vec<StatisticsAuthor>,
    pub authors_by_words: Vec<StatisticsAuthor>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LibraryStatistics {
    /// Disk space the library file takes, as `du` counts it.
    pub size_bytes: u64,
    /// The same, the way `du -h` would put it ("1.2 GB").
    pub size_display: String,
    pub total_works: u64,
    /// Every source the app reads, in display order, then any source the
    /// library holds works from that the app no longer knows.
    pub sources: Vec<SourceStatistics>,
    /// When these were calculated (UTC datetime).
    pub calculated_at: String,
}

static STATISTICS: LazyLock<RwLock<Option<Arc<LibraryStatistics>>>> = LazyLock::new(Default::default);

/// The statistics as last calculated; None until the first calculation
/// for this library.
pub fn cached() -> Option<Arc<LibraryStatistics>> {
    STATISTICS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_cached(statistics: Option<LibraryStatistics>) {
    *STATISTICS.write().unwrap_or_else(|e| e.into_inner()) = statistics.map(Arc::new);
}

/// Who a work is credited to: a users row when the byline is linked to
/// one, otherwise the name as written.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AuthorKey {
    Row(i64),
    Name(String),
}

/// What the statistics need of one work, copied out of the works mirror
/// so the calculation runs without holding the library.
#[derive(Debug, Clone)]
pub struct WorkFigures {
    id: u64,
    source: String,
    title: String,
    byline: String,
    words: u64,
    authors: Vec<(AuthorKey, String)>,
}

impl Storage {
    /// Every held (non-stub) work's figures, from the in-memory mirrors.
    pub fn statistics_works(&self) -> Vec<WorkFigures> {
        self.works_cache.all().iter().map(|work| {
            let summary = &work.summary;
            let linked: Vec<(AuthorKey, String)> = work.author_ids.iter()
                .filter_map(|id| self.users_cache.get(*id).map(|user| (AuthorKey::Row(*id), user.username.clone())))
                .collect();
            let authors = if linked.is_empty() {
                summary.authors.iter().filter(|name| !name.trim().is_empty())
                    .map(|name| (AuthorKey::Name(name.clone()), name.clone())).collect()
            } else {
                linked
            };
            WorkFigures {
                id: summary.id,
                source: summary.source.clone(),
                title: summary.title.clone(),
                byline: summary.authors.join(", "),
                words: summary.word_count.unwrap_or(0),
                authors,
            }
        }).collect()
    }
}

/// Disk space taken by the library file and its write-ahead sidecars, in
/// allocated blocks — what `du` reports, not the file's length.
pub fn disk_usage(db_path: Option<&str>) -> u64 {
    let Some(path) = db_path else { return 0 };
    ["", "-wal", "-shm"].iter()
        .filter_map(|suffix| std::fs::metadata(format!("{path}{suffix}")).ok())
        .map(|meta| allocated(&meta))
        .sum()
}

#[cfg(unix)]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

/// A byte count the way `du -h` puts it: powers of 1024, one decimal
/// below ten of a unit, whole numbers above.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 { return format!("{bytes} B") }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let tenths = (value * 10.0).round() / 10.0;
    if tenths < 10.0 {
        format!("{tenths:.1} {}", UNITS[unit])
    } else if value.round() >= 1024.0 && unit < UNITS.len() - 1 {
        // Rounding reached the next unit.
        format!("1.0 {}", UNITS[unit + 1])
    } else {
        format!("{} {}", value.round() as u64, UNITS[unit])
    }
}

/// One source's works, longest first, at most `TOP_COUNT`.
fn longest_works(works: &[&WorkFigures]) -> Vec<StatisticsWork> {
    let mut sorted: Vec<&&WorkFigures> = works.iter().collect();
    sorted.sort_by(|a, b| b.words.cmp(&a.words).then_with(|| a.title.cmp(&b.title)).then_with(|| a.id.cmp(&b.id)));
    sorted.into_iter().take(TOP_COUNT).map(|work| StatisticsWork {
        work_id: work.id, title: work.title.clone(), authors: work.byline.clone(), words: work.words,
    }).collect()
}

/// Every author credited on one source's works, with their totals. A
/// work with several authors counts in full for each of them.
fn author_totals(works: &[&WorkFigures]) -> Vec<StatisticsAuthor> {
    let mut totals: HashMap<&AuthorKey, StatisticsAuthor> = HashMap::new();
    for work in works {
        for (key, name) in &work.authors {
            let entry = totals.entry(key)
                .or_insert_with(|| StatisticsAuthor { name: name.clone(), works: 0, words: 0 });
            entry.works += 1;
            entry.words += work.words;
        }
    }
    totals.into_values().collect()
}

fn top_authors(mut authors: Vec<StatisticsAuthor>, by_words: bool) -> Vec<StatisticsAuthor> {
    authors.sort_by(|a, b| {
        let (first, second) = if by_words { (b.words.cmp(&a.words), b.works.cmp(&a.works)) }
                              else { (b.works.cmp(&a.works), b.words.cmp(&a.words)) };
        first.then(second).then_with(|| a.name.cmp(&b.name))
    });
    authors.truncate(TOP_COUNT);
    authors
}

/// The sources the statistics list: the app's own, in display order,
/// then any other source id the library holds works from.
fn listed_sources(known: &[(String, String)], works: &[WorkFigures]) -> Vec<(String, String)> {
    let mut listed = known.to_vec();
    let mut unknown: Vec<&str> = works.iter().map(|w| w.source.as_str())
        .filter(|id| !known.iter().any(|(known_id, _)| known_id == id)).collect();
    unknown.sort_unstable();
    unknown.dedup();
    listed.extend(unknown.into_iter().map(|id| (id.to_string(), id.to_string())));
    listed
}

/// Calculate the statistics, reporting each step to `progress` as
/// (1-based step, total steps, what the step is) before it runs.
///
/// The steps are the sets of figures produced: the library's size, its
/// work count, the count per source, then three lists for each source.
/// `read_works` is called once, in the step that counts works. `known`
/// is the app's sources as (id, name) in display order.
pub fn calculate(
    db_path: Option<&str>,
    known: &[(String, String)],
    read_works: impl FnOnce() -> Vec<WorkFigures>,
    mut progress: impl FnMut(u32, u32, &str),
) -> LibraryStatistics {
    // Sources no longer known to the app only show once the works are
    // read; they are rare, so the total may grow by their steps then.
    let mut total = 3 + 3 * known.len() as u32;
    let mut step = 0;
    let mut advance = |total: u32, label: &str| {
        step += 1;
        progress(step, total, label);
    };

    advance(total, "Measuring the library's size");
    let size_bytes = disk_usage(db_path);

    advance(total, "Counting works");
    let works = read_works();
    let total_works = works.len() as u64;
    let sources = listed_sources(known, &works);
    total = 3 + 3 * sources.len() as u32;

    advance(total, "Counting works per source");
    let mut by_source: HashMap<&str, Vec<&WorkFigures>> = HashMap::new();
    for work in &works {
        by_source.entry(work.source.as_str()).or_default().push(work);
    }

    let none = Vec::new();
    let sources = sources.into_iter().map(|(source, name)| {
        let held = by_source.get(source.as_str()).unwrap_or(&none);
        advance(total, &format!("{name}: longest stories"));
        let longest = longest_works(held);
        advance(total, &format!("{name}: authors by work count"));
        let authors = author_totals(held);
        let authors_by_works = top_authors(authors.clone(), false);
        advance(total, &format!("{name}: authors by word count"));
        let authors_by_words = top_authors(authors, true);
        SourceStatistics {
            works: held.len() as u64, source, name,
            longest_works: longest, authors_by_works, authors_by_words,
        }
    }).collect();

    LibraryStatistics {
        size_bytes,
        size_display: human_size(size_bytes),
        total_works,
        sources,
        calculated_at: crate::timefmt::now_utc_datetime(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(id: u64, source: &str, title: &str, words: u64, authors: &[&str]) -> WorkFigures {
        WorkFigures {
            id, source: source.to_string(), title: title.to_string(), byline: authors.join(", "), words,
            authors: authors.iter().map(|a| (AuthorKey::Name(a.to_string()), a.to_string())).collect(),
        }
    }

    fn known() -> Vec<(String, String)> {
        vec![("ao3".to_string(), "AO3".to_string()), ("scribblehub".to_string(), "ScribbleHub".to_string())]
    }

    #[test]
    fn sizes_read_like_du() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1025), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(10 * 1024), "10 KB");
        assert_eq!(human_size(1_288_490_189), "1.2 GB");
        assert_eq!(human_size(1024 * 1024 * 1024 - 1), "1.0 GB");
        assert_eq!(human_size(345 * 1024 * 1024), "345 MB");
    }

    #[test]
    fn every_step_is_reported_once_in_order() {
        let mut seen = Vec::new();
        let stats = calculate(None, &known(), Vec::new, |step, total, label| seen.push((step, total, label.to_string())));
        assert_eq!(seen.len(), 9, "three library steps and three per source");
        assert_eq!(seen.iter().map(|s| s.0).collect::<Vec<_>>(), (1..=9).collect::<Vec<_>>());
        assert!(seen.iter().all(|s| s.1 == 9));
        assert_eq!(seen[0].2, "Measuring the library's size");
        assert_eq!(seen[3].2, "AO3: longest stories");
        assert_eq!(seen[8].2, "ScribbleHub: authors by word count");
        assert_eq!((stats.total_works, stats.size_bytes), (0, 0));
        assert_eq!(stats.sources.len(), 2);
        assert!(stats.sources.iter().all(|s| s.works == 0 && s.longest_works.is_empty()));
    }

    #[test]
    fn a_source_gets_its_own_tops() {
        let works = vec![
            work(1, "ao3", "Short", 100, &["ann"]),
            work(2, "ao3", "Long", 9_000, &["bea"]),
            work(3, "ao3", "Middle", 500, &["ann", "bea"]),
            work(4, "ao3", "Another", 200, &["ann"]),
            work(5, "scribblehub", "Elsewhere", 70_000, &["ann"]),
        ];
        let stats = calculate(None, &known(), || works, |_, _, _| {});
        assert_eq!(stats.total_works, 5);
        let ao3 = &stats.sources[0];
        assert_eq!((ao3.source.as_str(), ao3.works), ("ao3", 4));
        assert_eq!(ao3.longest_works.iter().map(|w| w.work_id).collect::<Vec<_>>(), vec![2, 3, 4, 1]);
        assert_eq!(ao3.longest_works[1].authors, "ann, bea");
        // ann has three works here (her ScribbleHub one is not counted); bea has the words.
        assert_eq!(ao3.authors_by_works[0], StatisticsAuthor { name: "ann".into(), works: 3, words: 800 });
        assert_eq!(ao3.authors_by_words[0], StatisticsAuthor { name: "bea".into(), works: 2, words: 9_500 });
        assert_eq!(stats.sources[1].longest_works[0].title, "Elsewhere");
    }

    #[test]
    fn tops_stop_at_five_and_unknown_sources_are_listed_last() {
        let mut works: Vec<WorkFigures> = (1..=8).map(|n| work(n, "ao3", &format!("W{n}"), n * 10, &[&format!("a{n}")])).collect();
        works.push(work(9, "gone", "Orphan", 5, &[]));
        let mut totals = Vec::new();
        let stats = calculate(None, &known(), || works, |_, total, _| totals.push(total));
        let ao3 = &stats.sources[0];
        assert_eq!(ao3.longest_works.len(), TOP_COUNT);
        assert_eq!(ao3.longest_works[0].work_id, 8);
        assert_eq!((ao3.authors_by_works.len(), ao3.authors_by_words.len()), (TOP_COUNT, TOP_COUNT));
        let last = stats.sources.last().unwrap();
        assert_eq!((last.source.as_str(), last.name.as_str(), last.works), ("gone", "gone", 1));
        assert!(last.authors_by_works.is_empty(), "a work with no byline credits nobody");
        assert_eq!(totals.last(), Some(&12), "the extra source's steps are counted once it is found");
        assert_eq!(totals.len(), 12);
    }
}
