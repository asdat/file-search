//! `file-search`: build a file-name index for a directory or a whole disk and query it.

use std::io::{BufRead, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use file_search_core::{
    Backend, Index, Kind, Query, QueryOptions, ScanOptions, ScanStats, WalkBackend,
    platform_backend, synthetic,
};

#[derive(Parser)]
#[command(version, about = "Instant file-name search over an in-memory index")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Scan a directory (or a whole disk) and save the index.
    Index {
        /// Directory to index, for example ~ or / or C:\
        path: PathBuf,
        /// Where to save the index [default: the user cache directory]
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[command(flatten)]
        scan: ScanArgs,
    },
    /// Search a saved index, or scan a directory first with --root.
    Search {
        /// Words that must all appear in the name; a word with a path separator is matched
        /// against the full path. With --regex, one regular expression.
        #[arg(required = true)]
        query: Vec<String>,
        /// Index file to search [default: the user cache directory]
        #[arg(short, long, conflicts_with = "root")]
        index: Option<PathBuf>,
        /// Scan this directory instead of loading a saved index.
        #[arg(long)]
        root: Option<PathBuf>,
        #[command(flatten)]
        query_args: QueryArgs,
        /// Print at most this many matches (0 for all).
        #[arg(short = 'n', long, default_value_t = 100)]
        limit: usize,
        /// Print only the number of matches.
        #[arg(long)]
        count: bool,
        /// Sort matches by path.
        #[arg(long)]
        sort: bool,
    },
    /// Scan a directory, keep the index up to date and answer queries typed on stdin.
    Watch {
        path: PathBuf,
        #[command(flatten)]
        scan: ScanArgs,
        #[command(flatten)]
        query_args: QueryArgs,
        /// Matches to print per query.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Measure scan and query times.
    Bench {
        /// Directory to scan; not needed with --synthetic.
        #[arg(required_unless_present = "synthetic")]
        path: Option<PathBuf>,
        /// Benchmark queries on an in-memory synthetic tree of this many entries instead.
        #[arg(long, conflicts_with = "path")]
        synthetic: Option<usize>,
        /// Queries to time, comma-separated (substring unless prefixed with `re:`).
        #[arg(
            short,
            long,
            value_delimiter = ',',
            default_value = "a,report,.pdf,main rs,re:^[0-9]+\\.log$,zzzqqq"
        )]
        queries: Vec<String>,
        /// Runs per query; the median and the fastest are reported.
        #[arg(long, default_value_t = 10)]
        runs: usize,
        #[command(flatten)]
        scan: ScanArgs,
    },
}

#[derive(Args, Clone, Default)]
struct ScanArgs {
    /// Use the portable directory walk even on NTFS.
    #[arg(long)]
    walk: bool,
    /// Do not cross into other file systems.
    #[arg(long)]
    one_file_system: bool,
    /// Directories to list but not descend into (repeatable).
    #[arg(long = "exclude", value_name = "DIR")]
    exclude: Vec<PathBuf>,
    /// Worker threads for the walk [default: one per core].
    #[arg(long)]
    threads: Option<usize>,
}

impl ScanArgs {
    fn options(&self) -> ScanOptions {
        let mut opts = ScanOptions {
            one_file_system: self.one_file_system,
            threads: self.threads,
            force_walk: self.walk,
            ..ScanOptions::default()
        };
        opts.exclude.extend(self.exclude.iter().cloned());
        opts
    }

    fn backend(&self) -> Box<dyn Backend> {
        if self.walk {
            Box::new(WalkBackend)
        } else {
            platform_backend()
        }
    }
}

#[derive(Args, Clone)]
struct QueryArgs {
    /// Treat the query as a regular expression matched against names.
    #[arg(short, long)]
    regex: bool,
    /// Match case exactly.
    #[arg(short, long)]
    case_sensitive: bool,
    /// Only files.
    #[arg(long, conflicts_with = "dirs")]
    files: bool,
    /// Only directories.
    #[arg(long)]
    dirs: bool,
}

impl QueryArgs {
    fn options(&self) -> QueryOptions {
        QueryOptions {
            case_sensitive: self.case_sensitive,
            regex: self.regex,
            kind: if self.files {
                Kind::Files
            } else if self.dirs {
                Kind::Dirs
            } else {
                Kind::Any
            },
        }
    }
}

fn default_index_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("FILE_SEARCH_INDEX") {
        return Ok(PathBuf::from(p));
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches"))
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
    };
    let base = base.context("cannot find a cache directory; pass --out / --index")?;
    Ok(base.join("file-search").join("index.fsidx"))
}

fn ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 10.0 {
        format!("{ms:.2} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

fn mib(bytes: usize) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn report_scan(backend: &dyn Backend, index: &Index, stats: &ScanStats) {
    eprintln!(
        "indexed {} entries ({} dirs, {} files) in {} via {} [{}]; {} unreadable dirs; {} in memory",
        index.live_count(),
        stats.dirs,
        stats.files,
        ms(stats.elapsed),
        stats.method,
        backend.name(),
        stats.errors,
        mib(index.heap_bytes()),
    );
    if let Some(note) = &stats.note {
        eprintln!("note: {note}");
    }
}

fn scan(path: &Path, args: &ScanArgs) -> Result<(Index, Box<dyn Backend>)> {
    let backend = args.backend();
    let (index, stats) = backend
        .scan(path, &args.options())
        .with_context(|| format!("scanning {}", path.display()))?;
    report_scan(backend.as_ref(), &index, &stats);
    Ok((index, backend))
}

/// Makes a path safe to show on a terminal. File names are attacker-controlled (any file in
/// the indexed tree can be named by someone else), and a name with an escape sequence in it
/// could otherwise move the cursor, rewrite earlier output, set the window title or, on some
/// terminals, write the clipboard. Control characters (C0, DEL and C1) are shown as `\xNN`
/// or `\u{NN}`; when a name needs escaping, all its backslashes are doubled so the output stays
/// unambiguous.
fn escape_for_terminal(text: &str) -> std::borrow::Cow<'_, str> {
    use std::fmt::Write as _;
    let needs = |c: char| c.is_control();
    if !text.chars().any(needs) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            c if (c as u32) < 0x80 && needs(c) => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if needs(c) => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Writes paths to stdout; a closed pipe (`| head`) ends the output quietly. On a terminal,
/// control characters in names are escaped; into a pipe or file, paths are written as they
/// are so scripts get the exact names.
fn print_matches(index: &Index, ids: &[u32], limit: usize, sort: bool) {
    let shown = if limit == 0 {
        ids.len()
    } else {
        limit.min(ids.len())
    };
    let paths: Vec<PathBuf> = if sort {
        let mut all: Vec<_> = ids.iter().map(|&id| index.path(id)).collect();
        all.sort();
        all.truncate(shown);
        all
    } else {
        ids[..shown].iter().map(|&id| index.path(id)).collect()
    };
    let stdout = std::io::stdout();
    let terminal = stdout.is_terminal();
    let mut out = BufWriter::new(stdout.lock());
    for p in paths {
        let shown = p.to_string_lossy();
        let line = if terminal {
            escape_for_terminal(&shown)
        } else {
            shown
        };
        if writeln!(out, "{line}").is_err() {
            return;
        }
    }
    let _ = out.flush();
}

fn cmd_index(path: &Path, out: Option<PathBuf>, args: &ScanArgs) -> Result<()> {
    let (index, _) = scan(path, args)?;
    let out = match out {
        Some(o) => o,
        None => default_index_path()?,
    };
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let t = Instant::now();
    index.save(&out)?;
    eprintln!("saved {} in {}", out.display(), ms(t.elapsed()));
    Ok(())
}

struct SearchArgs {
    query: Vec<String>,
    index: Option<PathBuf>,
    root: Option<PathBuf>,
    query_args: QueryArgs,
    limit: usize,
    count: bool,
    sort: bool,
}

fn cmd_search(a: SearchArgs) -> Result<()> {
    let verbose = std::io::stderr().is_terminal();
    let index = match a.root {
        Some(root) => scan(&root, &ScanArgs::default())?.0,
        None => {
            let p = match a.index {
                Some(p) => p,
                None => default_index_path()?,
            };
            if !p.exists() {
                bail!(
                    "no index at {}; run `file-search index <PATH>` first or pass --root",
                    p.display()
                );
            }
            let t = Instant::now();
            let index = Index::load(&p)?;
            if verbose {
                eprintln!(
                    "loaded {} entries in {}",
                    index.live_count(),
                    ms(t.elapsed())
                );
            }
            index
        }
    };
    let text = a.query.join(" ");
    let t = Instant::now();
    let ids = index.search(&text, &a.query_args.options())?;
    let took = t.elapsed();
    if a.count {
        println!("{}", ids.len());
    } else {
        print_matches(&index, &ids, a.limit, a.sort);
    }
    if verbose {
        eprintln!("{} matches in {}", ids.len(), ms(took));
    }
    Ok(())
}

fn cmd_watch(path: &Path, args: &ScanArgs, qargs: &QueryArgs, limit: usize) -> Result<()> {
    let (index, backend) = scan(path, args)?;
    let shared = Arc::new(RwLock::new(index));
    let handle = backend.watch(shared.clone())?;
    eprintln!("watching for changes; type a query and press Enter (Ctrl-D to quit)");
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let ix = shared.read().unwrap();
        let t = Instant::now();
        match ix.search(text, &qargs.options()) {
            Ok(ids) => {
                let took = t.elapsed();
                print_matches(&ix, &ids, limit, false);
                eprintln!(
                    "{} matches in {}; index has {} entries; {} change events, {} entries changed",
                    ids.len(),
                    ms(took),
                    ix.live_count(),
                    handle.stats.events.load(Ordering::Relaxed),
                    handle.stats.changes.load(Ordering::Relaxed),
                );
            }
            Err(e) => eprintln!("error: {e}"),
        }
    }
    Ok(())
}

fn time_query(index: &Index, q: &Query, runs: usize) -> (Duration, Duration, usize) {
    let mut times = Vec::with_capacity(runs);
    let mut hits = 0;
    for _ in 0..runs.max(1) {
        let t = Instant::now();
        hits = index.run(q).len();
        times.push(t.elapsed());
    }
    times.sort();
    (times[times.len() / 2], times[0], hits)
}

fn cmd_bench(
    path: Option<PathBuf>,
    synth: Option<usize>,
    queries: &[String],
    runs: usize,
    args: &ScanArgs,
) -> Result<()> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    println!("threads: {threads}");
    let index = match (synth, path) {
        (Some(n), _) => {
            let t = Instant::now();
            let ix = synthetic::synthetic(Path::new("/synthetic"), n, 42);
            println!(
                "synthetic tree: {} entries generated in {}, {} in memory",
                ix.live_count(),
                ms(t.elapsed()),
                mib(ix.heap_bytes())
            );
            ix
        }
        (None, Some(p)) => {
            let backend = args.backend();
            let (ix, stats) = backend.scan(&p, &args.options())?;
            println!(
                "scan {}: {} entries ({} dirs, {} files, {} unreadable dirs) in {} via {}; {} in memory",
                p.display(),
                ix.live_count(),
                stats.dirs,
                stats.files,
                stats.errors,
                ms(stats.elapsed),
                stats.method,
                mib(ix.heap_bytes())
            );
            if let Some(note) = &stats.note {
                println!("note: {note}");
            }
            ix
        }
        (None, None) => bail!("give a path or --synthetic N"),
    };
    // A fresh directory with a random name and owner-only permissions.
    let dir = tempfile::Builder::new()
        .prefix("file-search-bench")
        .tempdir()?;
    let file = dir.path().join("bench.fsidx");
    let t = Instant::now();
    index.save(&file)?;
    let save = t.elapsed();
    let size = std::fs::metadata(&file)?.len();
    let t = Instant::now();
    let loaded = Index::load(&file)?;
    let load = t.elapsed();
    drop(dir);
    if loaded.live_count() != index.live_count() {
        bail!("index file round trip lost entries");
    }
    println!(
        "index file: {} saved in {}, loaded in {}",
        mib(size as usize),
        ms(save),
        ms(load)
    );
    println!(
        "{:<24} {:>10} {:>12} {:>12}",
        "query", "matches", "median", "fastest"
    );
    for raw in queries {
        let (text, regex) = match raw.strip_prefix("re:") {
            Some(r) => (r, true),
            None => (raw.as_str(), false),
        };
        let q = Query::new(
            text,
            &QueryOptions {
                regex,
                ..Default::default()
            },
        )?;
        let (median, fastest, hits) = time_query(&index, &q, runs);
        println!(
            "{:<24} {:>10} {:>12} {:>12}",
            raw,
            hits,
            ms(median),
            ms(fastest)
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Index { path, out, scan } => cmd_index(&path, out, &scan),
        Command::Search {
            query,
            index,
            root,
            query_args,
            limit,
            count,
            sort,
        } => cmd_search(SearchArgs {
            query,
            index,
            root,
            query_args,
            limit,
            count,
            sort,
        }),
        Command::Watch {
            path,
            scan,
            query_args,
            limit,
        } => cmd_watch(&path, &scan, &query_args, limit),
        Command::Bench {
            path,
            synthetic,
            queries,
            runs,
            scan,
        } => cmd_bench(path, synthetic, &queries, runs, &scan),
    }
}

#[cfg(test)]
mod tests {
    use super::escape_for_terminal;

    #[test]
    fn terminal_output_escapes_control_characters() {
        // ESC ] 52 writes the clipboard on some terminals; ESC [ 2 J clears the screen.
        let name = "/home/u/x\u{1b}]52;c;aGVsbG8=\u{7}\u{1b}[2J\u{9b}31m\r\n.txt";
        let shown = escape_for_terminal(name);
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
        assert_eq!(
            shown,
            "/home/u/x\\x1b]52;c;aGVsbG8=\\x07\\x1b[2J\\u{9b}31m\\x0d\\x0a.txt"
        );
    }

    #[test]
    fn plain_names_are_unchanged() {
        assert_eq!(
            escape_for_terminal("/data/Docs/Report é.TXT"),
            "/data/Docs/Report é.TXT"
        );
        // A backslash is doubled only once escaping is needed, so ordinary Windows paths
        // print unchanged.
        assert_eq!(escape_for_terminal(r"C:\Users\me"), r"C:\Users\me");
        assert_eq!(escape_for_terminal("a\\b\u{7}"), "a\\\\b\\x07");
    }
}
