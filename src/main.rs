mod ax;
mod classify;
mod db;
mod eval;
mod links;
mod messages;
mod plan;
mod state;
mod text;
mod tui;

use std::io::{IsTerminal, Write, stderr, stdin, stdout};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::builder::styling::{AnsiColor, Styles};
use clap::{Args, CommandFactory, Parser, Subcommand};
use serde_json::json;

use classify::{Classifier, DEFAULT_MODEL, Verdict};
use db::{Contacts, Folder, MessagesDb, Thread};
use messages::{Done, Messages, Options};
use plan::{DEFAULT_THRESHOLD, Group, Scope, decide, should_report};
use state::State;

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::Red.on_default().bold())
    .usage(AnsiColor::Red.on_default().bold())
    .literal(AnsiColor::Yellow.on_default())
    .placeholder(AnsiColor::BrightBlack.on_default());

#[derive(Parser)]
#[command(
    name = "spamurai",
    version,
    styles = STYLES,
    about = "Cut spam out of Apple Messages",
    long_about = "Cut spam out of Apple Messages.\n\n\
        GPT Terra sorts each conversation from an unknown sender. Spam, marketing, old codes and finished \
        deliveries are deleted from all your devices, and spam is reported to Apple. You decide about \
        the unclear ones.\n\n\
        Run it without a command to open the interactive view.",
    after_help = "Examples:\n  \
        spamurai                   Review and delete in the interactive view\n  \
        spamurai scan              Show the groups. Changes nothing\n  \
        spamurai clean --dry-run   Rehearse each deletion, then press Cancel\n  \
        spamurai clean --yes       Delete everything outside Review and Keep",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
    #[command(flatten)]
    scan: ScanArgs,
}

#[derive(Args, Clone)]
struct ScanArgs {
    /// Which conversations to check
    #[arg(long, value_enum, default_value_t = Scope::Auto, global = true, hide_possible_values = true,
          value_name = "auto|spam|unknown|all")]
    scope: Scope,
    /// Lowest score, from 50 to 100, that counts as spam
    #[arg(long, default_value_t = DEFAULT_THRESHOLD, global = true, value_name = "SCORE",
          value_parser = clap::value_parser!(u8).range(50..=100))]
    threshold: u8,
    /// OpenAI model
    #[arg(long, default_value = DEFAULT_MODEL, global = true, env = "SPAMURAI_MODEL", hide_env = true)]
    model: String,
    /// Ask the model again instead of using saved scores
    #[arg(long, global = true)]
    fresh: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sort conversations into groups and change nothing
    Scan {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete spam, marketing, old codes and finished deliveries
    Clean {
        /// Open each delete dialog, then press Cancel
        #[arg(long, short = 'n')]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long, short)]
        yes: bool,
        /// Never report to Apple
        #[arg(long)]
        no_report: bool,
        /// Only these groups. Without it, all four
        #[arg(long, value_enum, value_delimiter = ',', value_name = "GROUP")]
        group: Vec<Group>,
        /// Only this sender. Repeat for more
        #[arg(long, value_name = "SENDER")]
        only: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Measure accuracy on your own spam, including Recently Deleted
    Eval {
        /// JSON file that maps a sender to "spam" or "legit"
        #[arg(long, value_name = "FILE")]
        labels: Option<PathBuf>,
        /// Print JSON with every conversation
        #[arg(long)]
        json: bool,
    },
    /// Manage the senders that are never checked
    Keep {
        /// Sender to keep. Without one, print the list
        sender: Option<String>,
        /// Remove the sender from the list
        #[arg(long, requires = "sender")]
        remove: bool,
    },
    /// Show what was deleted
    Log {
        /// Number of entries
        #[arg(long, short = 'l', default_value_t = 30)]
        limit: usize,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Check permissions and settings
    Doctor,
    /// Print a shell completion script
    Completions { shell: clap_complete::Shell },
    /// Open the interactive view with made-up conversations
    #[command(hide = true)]
    Demo,
}

fn main() -> ExitCode {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{} {error:#}", paint(stderr().is_terminal(), "1;31", "error:"));
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let args = cli.scan;
    match cli.command {
        None if stdout().is_terminal() && stdin().is_terminal() => tui::run(tui::Live::new(args)?)?,
        None => Cli::command().print_help()?,
        Some(Cmd::Demo) => tui::run(tui::Demo)?,
        Some(Cmd::Scan { json }) => scan(&args, json)?,
        Some(Cmd::Clean { dry_run, yes, no_report, group, only, json }) => {
            return clean(&args, Options { report: !no_report, rehearse: dry_run }, yes, &only, &group, json);
        }
        Some(Cmd::Eval { labels, json }) => evaluate(&args, labels, json)?,
        Some(Cmd::Keep { sender, remove }) => keep(sender, remove)?,
        Some(Cmd::Log { limit, json }) => log(limit, json)?,
        Some(Cmd::Doctor) => return Ok(doctor()),
        Some(Cmd::Completions { shell }) => {
            clap_complete::generate(shell, &mut Cli::command(), "spamurai", &mut stdout());
        }
    }
    Ok(ExitCode::SUCCESS)
}

struct Scored {
    thread: Thread,
    verdict: Result<Verdict>,
    group: Option<Group>,
    hold: Option<&'static str>,
}

fn score(args: &ScanArgs, only: &[String]) -> Result<Vec<Scored>> {
    let db = MessagesDb::open()?;
    let state = State::open()?;
    let mut threads = plan::candidates(&db, &state, args.scope)?;
    if !only.is_empty() {
        let keys: Vec<String> = only.iter().map(|s| text::exact_key(s)).collect();
        threads.retain(|t| keys.contains(&text::exact_key(&t.handle)));
    }
    if threads.is_empty() {
        return Ok(Vec::new());
    }
    let classifier = Classifier::new(&args.model, db.own_addresses()?)?;
    let mut verdicts: Vec<Option<Result<Verdict>>> = threads.iter().map(|_| None).collect();
    let total = threads.len();
    let mut done = 0;
    classifier.run(&threads, Some(&state), args.fresh, |o| {
        verdicts[o.index] = Some(o.result);
        done += 1;
        progress("Scoring", done, total);
    });
    Ok(threads
        .into_iter()
        .zip(verdicts)
        .filter_map(|(thread, verdict)| {
            let verdict = verdict?;
            let (group, hold) = match &verdict {
                Ok(v) => {
                    let (group, hold) = decide(&thread, v, args.threshold);
                    (Some(group), hold)
                }
                Err(_) => (None, None),
            };
            Some(Scored { thread, verdict, group, hold })
        })
        .collect())
}

fn scan(args: &ScanArgs, json: bool) -> Result<()> {
    let mut rows = score(args, &[])?;
    sort(&mut rows);
    if json {
        let out: Vec<_> = rows
            .iter()
            .map(|r| {
                json!({
                    "handle": r.thread.handle,
                    "service": r.thread.service,
                    "folder": r.thread.folder,
                    "last_message": text::when(r.thread.last_unix()),
                    "messages": r.thread.total,
                    "group": r.group,
                    "hold": r.hold,
                    "verdict": r.verdict.as_ref().ok(),
                    "error": r.verdict.as_ref().err().map(|e| format!("{e:#}")),
                    "preview": r.thread.preview(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("Nothing to check.");
        return Ok(());
    }
    print_rows(&rows);
    failures(&rows)
}

fn failures(rows: &[Scored]) -> Result<()> {
    let failed = rows.iter().filter(|r| r.verdict.is_err()).count();
    match rows.iter().find_map(|r| r.verdict.as_ref().err()) {
        Some(error) => bail!("{failed} of {} could not be scored: {error:#}", rows.len()),
        None => Ok(()),
    }
}

fn sort(rows: &mut [Scored]) {
    rows.sort_by_key(|r| {
        let score = r.verdict.as_ref().map_or(0, |v| v.spam_probability);
        (r.group.map_or(usize::MAX, |g| g as usize), std::cmp::Reverse(score))
    });
}

fn group_color(group: Option<Group>) -> &'static str {
    match group {
        Some(Group::Spam) => "1;31",
        Some(Group::Marketing) => "1;35",
        Some(Group::Codes) => "1;36",
        Some(Group::Delivered) => "1;34",
        Some(Group::Review) => "1;33",
        Some(Group::Keep) => "1;32",
        None => "1;31",
    }
}

/// Expects rows in the order of `sort`.
fn print_rows(rows: &[Scored]) {
    let color = stdout().is_terminal();
    let width = crossterm::terminal::size().map_or(100, |s| s.0 as usize).max(60);
    for (n, chunk) in rows.chunk_by(|a, b| a.group == b.group).enumerate() {
        let group = chunk[0].group;
        let name = group.map_or("no score", Group::label);
        let title = format!("{}{} {}", name[..1].to_uppercase(), &name[1..], chunk.len());
        println!("{}{}", if n > 0 { "\n" } else { "" }, paint(color, group_color(group), &title));
        for row in chunk {
            let note = match &row.verdict {
                Ok(v) => v.summary.clone(),
                Err(error) => format!("{error:#}"),
            };
            let note = row.hold.map_or(note.clone(), |hold| format!("{note} ({hold})"));
            let line = format!("  {:<22} {note}", text::pretty_handle(&row.thread.handle));
            println!("{}", clip(&line, width));
        }
    }
}

fn clean(
    args: &ScanArgs,
    options: Options,
    yes: bool,
    only: &[String],
    groups: &[Group],
    json: bool,
) -> Result<ExitCode> {
    let mut rows = score(args, only)?;
    sort(&mut rows);
    let review = rows.iter().filter(|r| r.group == Some(Group::Review)).count();
    let score_error = failures(&rows).err();
    let targets: Vec<Scored> = rows
        .into_iter()
        .filter(|r| r.group.is_some_and(|g| g.is_deleted() && (groups.is_empty() || groups.contains(&g))))
        .collect();
    if targets.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("Nothing to delete.{}", review_hint(review));
        }
        return score_error.map_or(Ok(ExitCode::SUCCESS), Err);
    }
    if !json {
        print_rows(&targets);
        println!();
    }
    if !yes && !options.rehearse {
        if !stdin().is_terminal() || json {
            bail!("add --yes to delete without a prompt");
        }
        print!("Delete {} from all your devices? [y/N] ", plural(targets.len(), "conversation"));
        stdout().flush()?;
        let mut answer = String::new();
        stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Nothing deleted.");
            return Ok(ExitCode::SUCCESS);
        }
    }

    let db = MessagesDb::open()?;
    let state = State::open()?;
    let mut app = Messages::connect()?;
    let color = stdout().is_terminal();
    let (mut finished, mut failed, mut out) = (0, 0, Vec::new());
    for row in &targets {
        let report = options.report && row.group.is_some_and(|g| should_report(g, row.verdict.as_ref().ok()));
        let result = app.delete(&db, &row.thread, Options { report, ..options });
        if let Ok(Done::Deleted { reported, .. }) = result {
            state.log(&row.thread.handle, row.verdict.as_ref().ok(), reported)?;
        }
        let name = text::pretty_handle(&row.thread.handle);
        if json {
            out.push(json!({
                "handle": row.thread.handle,
                "group": row.group,
                "result": result.as_ref().ok(),
                "error": result.as_ref().err().map(|e| format!("{e:#}")),
            }));
        } else {
            match &result {
                Ok(done) => println!("{} {name:<22} {}", paint(color, "32", "✓"), describe(*done)),
                Err(error) => println!("{} {name:<22} {error:#}", paint(color, "31", "✗")),
            }
        }
        if result.is_ok() { finished += 1 } else { failed += 1 }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        let verb = if options.rehearse { "rehearsed, nothing deleted" } else { "deleted" };
        println!(
            "\n{finished} {verb}{}.{}",
            if failed > 0 { format!(", {failed} failed") } else { String::new() },
            review_hint(review)
        );
    }
    if let Some(error) = score_error {
        return Err(error);
    }
    Ok(if failed > 0 { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

fn describe(done: Done) -> &'static str {
    match done {
        Done::Deleted { reported: true, .. } => "deleted and reported",
        Done::Deleted { all_devices: false, .. } => "deleted on this Mac only",
        Done::Deleted { .. } => "deleted",
        Done::Rehearsed { can_report: true, .. } => "ready to delete and report",
        Done::Rehearsed { .. } => "ready to delete",
    }
}

fn review_hint(count: usize) -> String {
    match count {
        0 => String::new(),
        n => format!(" {n} to review: run spamurai"),
    }
}

fn evaluate(args: &ScanArgs, labels: Option<PathBuf>, json: bool) -> Result<()> {
    let db = MessagesDb::open()?;
    let state = State::open()?;
    let mut classifier = Classifier::new(&args.model, db.own_addresses()?)?;
    classifier.blind = true;
    let report =
        eval::run(&db, &classifier, &state, args.fresh, labels.as_deref(), args.threshold, |d, t| {
            progress("Scoring", d, t)
        })?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
        return Ok(());
    }
    let color = stdout().is_terminal();
    let head: String = Group::ALL.iter().map(|g| format!("{:>11}", g.label())).collect();
    println!("{}", paint(color, "1", &format!("{:<20}{:>6}{head}", "", "total")));
    let line = |name: &str, folder, spam| {
        let total = report.count(folder, spam, None);
        if total > 0 {
            let cells: String =
                Group::ALL.iter().map(|g| format!("{:>11}", report.count(folder, spam, Some(*g)))).collect();
            println!("{name:<20}{total:>6}{cells}");
        }
    };
    line("Labeled spam", None, Some(Some(true)));
    line("Labeled legit", None, Some(Some(false)));
    line("No label: unknown", Some(Folder::Unknown), Some(None));
    line("No label: main", Some(Folder::Main), Some(None));

    let missed: Vec<_> = report
        .rows
        .iter()
        .filter(|r| match r.spam {
            Some(true) => !r.group.is_some_and(Group::is_deleted),
            _ => r.group == Some(Group::Spam),
        })
        .collect();
    if !missed.is_empty() {
        println!("\n{}", paint(color, "1", "Disagreements with the label"));
        for r in missed {
            let (score, why) = match &r.verdict {
                Ok(v) => (v.spam_probability.to_string(), v.category.clone()),
                Err(e) => ("!".into(), format!("{e:#}")),
            };
            println!(
                "{score:>3} {:<22} {why:<16} {}",
                text::pretty_handle(&r.thread.handle),
                clip(&r.thread.preview(), 70)
            );
        }
    }
    if !report.latencies.is_empty() {
        println!(
            "\n{} requests in {:.1}s, p50 {:.1}s, p95 {:.1}s, {}% of input cached, ${:.3}",
            report.latencies.len(),
            report.wall.as_secs_f32(),
            report.percentile(0.5).as_secs_f32(),
            report.percentile(0.95).as_secs_f32(),
            100 * report.usage.cached / report.usage.input.max(1),
            report.cost()
        );
    }
    Ok(())
}

fn keep(sender: Option<String>, remove: bool) -> Result<()> {
    let state = State::open()?;
    match sender {
        None => {
            let kept = state.kept()?;
            if kept.is_empty() {
                println!("No kept senders.");
            }
            kept.iter().for_each(|h| println!("{}", text::pretty_handle(h)));
        }
        Some(sender) if remove => {
            if !state.unkeep(&sender)? {
                bail!("{sender} is not on the list");
            }
        }
        Some(sender) => state.keep(&sender)?,
    }
    Ok(())
}

fn log(limit: usize, json: bool) -> Result<()> {
    let entries = State::open()?.history(limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if entries.is_empty() {
        println!("Nothing deleted yet.");
    }
    if !json {
        for e in entries {
            println!(
                "{}  {:<22} {:>3} {:<18} {}",
                e.when,
                text::pretty_handle(&e.handle),
                e.spam_probability,
                e.category,
                if e.reported { "reported" } else { "" }
            );
        }
    }
    Ok(())
}

fn doctor() -> ExitCode {
    let color = stdout().is_terminal();
    let mut healthy = true;
    let mut line = |ok: bool, name: &str, detail: String| {
        healthy &= ok;
        println!(
            "{} {name:<16} {detail}",
            if ok { paint(color, "32", "✓") } else { paint(color, "31", "✗") }
        );
    };
    match MessagesDb::open().and_then(|db| db.threads(&[Folder::Unknown, Folder::Spam], db::Source::Inbox)) {
        Ok(threads) => {
            let by = db::count_by_folder(&threads);
            let of = |f| by.get(&f).copied().unwrap_or(0);
            line(
                true,
                "Messages data",
                format!("{} unknown, {} spam", of(Folder::Unknown), of(Folder::Spam)),
            );
        }
        Err(e) => line(false, "Messages data", format!("{e:#}")),
    }
    match Contacts::load() {
        Ok(c) => line(true, "Contacts", format!("{} numbers and addresses", c.len())),
        Err(e) => line(false, "Contacts", format!("{e:#}")),
    }
    let trusted = ax::trusted(false);
    line(
        trusted,
        "Accessibility",
        if trusted { "allowed" } else { "allow your terminal in System Settings > Privacy & Security" }
            .into(),
    );
    match classify::api_key() {
        Ok(_) => line(true, "OpenAI key", "found".into()),
        Err(e) => line(false, "OpenAI key", format!("{e:#}")),
    }
    let (screening, junk) = db::filtering();
    let on = |b| if b { "on" } else { "off" };
    line(true, "Filtering", format!("unknown senders {}, spam {}", on(screening), on(junk)));
    if healthy { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn progress(verb: &str, done: usize, total: usize) {
    let mut err = stderr();
    if err.is_terminal() {
        let _ = if done == total { write!(err, "\r\x1b[2K") } else { write!(err, "\r{verb} {done}/{total}") };
        let _ = err.flush();
    }
}

fn paint(on: bool, code: &str, text: &str) -> String {
    if on && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn clip(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut used = 0;
    let mut out = String::new();
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used > width {
            out.pop();
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}
