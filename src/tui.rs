use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap};

use crate::classify::{Classifier, Verdict};
use crate::db::{Folder, Message, MessagesDb, Thread};
use crate::messages::{Done, Messages, Options};
use crate::plan::{self, DEFAULT_THRESHOLD, Group, decide, should_report};
use crate::state::State;
use crate::{ScanArgs, plural, text};

const RED: Color = Color::Rgb(255, 77, 94);
const GOLD: Color = Color::Rgb(255, 190, 92);
const JADE: Color = Color::Rgb(94, 214, 160);
const INK: Color = Color::Rgb(236, 232, 226);
const MUTED: Color = Color::Rgb(138, 134, 146);
const FAINT: Color = Color::Rgb(68, 65, 78);
const RAISED: Color = Color::Rgb(44, 38, 52);
const ON_ACCENT: Color = Color::Rgb(24, 18, 24);

pub enum Event {
    Loaded(Vec<Thread>),
    Scored(usize, Result<Verdict>),
    ScanDone,
    Deleting(usize),
    Deleted(usize, Result<Done>),
    DeleteDone,
    Failed(String),
}

/// Where conversations come from and how they are deleted. Both calls return at once.
pub trait Backend {
    fn scan(&self, tx: Sender<Event>);
    fn delete(&self, batch: Vec<Job>, tx: Sender<Event>);
    fn keep(&self, handle: &str) -> Result<()>;
    fn threshold(&self) -> u8;
    fn model(&self) -> &str;
}

pub struct Live {
    args: ScanArgs,
    state: State,
}

impl Live {
    pub fn new(args: ScanArgs) -> Result<Self> {
        MessagesDb::open()?;
        crate::classify::api_key()?;
        Ok(Self { args, state: State::open()? })
    }
}

impl Backend for Live {
    fn scan(&self, tx: Sender<Event>) {
        let args = self.args.clone();
        std::thread::spawn(move || {
            let work = || -> Result<()> {
                let db = MessagesDb::open()?;
                let state = State::open()?;
                let threads = plan::candidates(&db, &state, args.scope)?;
                tx.send(Event::Loaded(threads.clone()))?;
                if !threads.is_empty() {
                    let classifier = Classifier::new(&args.model, db.own_addresses()?)?;
                    classifier.run(&threads, Some(&state), args.fresh, |o| {
                        let _ = tx.send(Event::Scored(o.index, o.result));
                    });
                }
                tx.send(Event::ScanDone)?;
                Ok(())
            };
            if let Err(error) = work() {
                let _ = tx.send(Event::Failed(format!("{error:#}")));
            }
        });
    }

    fn delete(&self, batch: Vec<Job>, tx: Sender<Event>) {
        std::thread::spawn(move || {
            let work = || -> Result<()> {
                let db = MessagesDb::open()?;
                let state = State::open()?;
                let mut app = Messages::connect()?;
                for Job { index, thread, verdict, report } in batch {
                    tx.send(Event::Deleting(index))?;
                    let result = app.delete(&db, &thread, Options { report, rehearse: false });
                    if let Ok(Done::Deleted { reported, .. }) = result {
                        state.log(&thread.handle, verdict.as_ref(), reported)?;
                    }
                    tx.send(Event::Deleted(index, result))?;
                }
                Ok(())
            };
            let end = match work() {
                Ok(()) => Event::DeleteDone,
                Err(error) => Event::Failed(format!("{error:#}")),
            };
            let _ = tx.send(end);
        });
    }

    fn keep(&self, handle: &str) -> Result<()> {
        self.state.keep(handle)
    }

    fn threshold(&self) -> u8 {
        self.args.threshold
    }

    fn model(&self) -> &str {
        &self.args.model
    }
}

/// Made-up conversations, for screenshots and for trying the keys.
pub struct Demo;

impl Demo {
    fn data() -> Vec<(Thread, Verdict)> {
        let now = jiff::Timestamp::now().as_second();
        #[allow(clippy::type_complexity)]
        let rows: [(&str, &str, Folder, &[&str], u8, &str, &str, &[&str]); 9] = [
            (
                "+12025550143",
                "SMS",
                Folder::Spam,
                &[
                    "BANK N0TICE: 900 parked on Acc:5145550123. Expires 6pm. Release: http://q7x.example/Ab3kZ STOP to end",
                ],
                99,
                "fake_payment",
                "Fake bank deposit with a throwaway link",
                &[
                    "Phone number used as the account",
                    "Zero for O in \"N0TICE\"",
                    "Random domain q7x.example",
                ],
            ),
            (
                "+12025550188",
                "SMS",
                Folder::Unknown,
                &[
                    "you have a 71% chance of WINNING 4,100,000 bucks today http://z0p.example/Lk2 STOP to end",
                ],
                99,
                "gambling",
                "Casino lure with invented odds",
                &["\"71% chance of WINNING\"", "Random domain z0p.example", "No sender identity"],
            ),
            (
                "+12025550171",
                "SMS",
                Folder::Unknown,
                &[
                    "Post office: your package is held, address incomplete. Update within 24h: http://post-redelivery-help.example/ca",
                ],
                98,
                "phishing",
                "Fake parcel notice with a lookalike domain",
                &["Courier impersonation", "24-hour deadline", "Domain is not a courier"],
            ),
            (
                "hr.team.7781@mail.example",
                "iMessage",
                Folder::Unknown,
                &[
                    "Hello, we saw your profile. Remote job, 60 min a day, $300 to $800 daily. Reply YES to start.",
                ],
                97,
                "job_or_investment",
                "Remote job scam from a personal address",
                &["Pay far above the work", "Generic email sender", "Asks for a reply to start"],
            ),
            (
                "+12025550119",
                "iMessage",
                Folder::Unknown,
                &["Hey, still good for tennis Sunday?", "It's Priya from the club"],
                58,
                "wrong_number",
                "Possible wrong number, no pitch yet",
                &["Names a person and a plan", "No link or request", "Common opener for long scams"],
            ),
            (
                "+18005550126",
                "SMS",
                Folder::Unknown,
                &[
                    "Northline Fitness: we miss you! 40% off all plans until Friday. northlinefitness.example/back",
                ],
                44,
                "marketing",
                "Gym promotion from a real-looking brand",
                &["Link matches the brand", "Unwanted advertising"],
            ),
            (
                "+12025550165",
                "SMS",
                Folder::Spam,
                &[
                    "Clinic update: your request was declined. Sign in to read the decision: https://l.clinic.example/uX",
                ],
                52,
                "transactional",
                "Clinic notice, domain could not be confirmed",
                &["Alarming notice", "Domain fits the clinic name"],
            ),
            (
                "72655",
                "SMS",
                Folder::Unknown,
                &["482913 is your Harbour Bikes login code."],
                2,
                "one_time_code",
                "Login code for Harbour Bikes",
                &["Plain one-time code", "No link"],
            ),
            (
                "+18335550107",
                "SMS",
                Folder::Unknown,
                &["Your parcel H77-201 was delivered. Rate us: https://swiftcourier.example/r/77"],
                6,
                "delivered",
                "Delivery confirmation",
                &["Specific parcel number", "Courier's own domain"],
            ),
        ];
        rows.into_iter()
            .enumerate()
            .map(|(i, (handle, service, folder, texts, score, category, summary, signals))| {
                let messages: Vec<Message> = texts
                    .iter()
                    .enumerate()
                    .map(|(n, t)| Message {
                        rowid: n as i64,
                        unix: now - 11_000 * (i as i64 + 1) + 60 * n as i64,
                        from_me: false,
                        text: (*t).to_owned(),
                        attachment: false,
                    })
                    .collect();
                (
                    Thread {
                        chat_id: i as i64,
                        handle: handle.into(),
                        service: service.into(),
                        folder,
                        group: false,
                        replied: false,
                        total: messages.len(),
                        messages,
                        earlier: Vec::new(),
                        shared_groups: 0,
                    },
                    Verdict {
                        signals: signals.iter().map(|s| (*s).to_owned()).collect(),
                        category: category.into(),
                        confidence: 96,
                        spam_probability: score,
                        summary: summary.into(),
                    },
                )
            })
            .collect()
    }
}

impl Backend for Demo {
    fn scan(&self, tx: Sender<Event>) {
        std::thread::spawn(move || {
            let (threads, verdicts): (Vec<_>, Vec<_>) = Demo::data().into_iter().unzip();
            let _ = tx.send(Event::Loaded(threads));
            for (index, verdict) in verdicts.into_iter().enumerate() {
                std::thread::sleep(Duration::from_millis(220));
                let _ = tx.send(Event::Scored(index, Ok(verdict)));
            }
            let _ = tx.send(Event::ScanDone);
        });
    }

    fn delete(&self, batch: Vec<Job>, tx: Sender<Event>) {
        std::thread::spawn(move || {
            for Job { index, report, .. } in batch {
                let _ = tx.send(Event::Deleting(index));
                std::thread::sleep(Duration::from_millis(700));
                let _ =
                    tx.send(Event::Deleted(index, Ok(Done::Deleted { reported: report, all_devices: true })));
            }
            let _ = tx.send(Event::DeleteDone);
        });
    }

    fn keep(&self, _: &str) -> Result<()> {
        Ok(())
    }

    fn threshold(&self) -> u8 {
        DEFAULT_THRESHOLD
    }

    fn model(&self) -> &str {
        "demo"
    }
}

const PLUM: Color = Color::Rgb(214, 128, 255);
const TEAL: Color = Color::Rgb(92, 205, 224);
const BLUE: Color = Color::Rgb(116, 156, 255);

fn style(group: Group) -> (&'static str, Color) {
    match group {
        Group::Spam => ("Spam", RED),
        Group::Marketing => ("Marketing", PLUM),
        Group::Codes => ("Codes", TEAL),
        Group::Delivered => ("Delivered", BLUE),
        Group::Review => ("Review", GOLD),
        Group::Keep => ("Keep", JADE),
    }
}

/// One conversation to delete.
pub struct Job {
    index: usize,
    thread: Thread,
    verdict: Option<Verdict>,
    report: bool,
}

struct Item {
    thread: Thread,
    verdict: Option<Result<Verdict>>,
    hold: Option<&'static str>,
    group: Option<Group>,
    marked: bool,
    deleting: bool,
    gone: bool,
    error: Option<String>,
}

impl Item {
    fn score(&self) -> Option<u8> {
        Some(self.scored()?.spam_probability)
    }

    fn scored(&self) -> Option<&Verdict> {
        self.verdict.as_ref()?.as_ref().ok()
    }

    fn report(&self) -> bool {
        self.group.is_some_and(|g| should_report(g, self.scored()))
    }
}

enum Mode {
    Browse,
    Confirm,
    Help,
}

struct App {
    items: Vec<Item>,
    tab: Group,
    picked_tab: bool,
    cursor: usize,
    scroll: u16,
    mode: Mode,
    loaded: bool,
    scanning: bool,
    deleting: Option<(usize, usize)>,
    deleted: usize,
    reported: usize,
    message: Option<(String, Color)>,
    threshold: u8,
    model: String,
    started: Instant,
    quit: bool,
}

pub fn run(backend: impl Backend) -> Result<()> {
    let (tx, rx) = channel();
    let mut app = App::new(backend.threshold(), backend.model());
    backend.scan(tx.clone());
    let mut terminal = ratatui::init();
    let result = app.run(&mut terminal, &backend, &tx, &rx);
    ratatui::restore();
    result?;
    if app.deleted > 0 {
        println!("{} deleted, {} reported to Apple.", app.deleted, app.reported);
    }
    Ok(())
}

impl App {
    fn new(threshold: u8, model: &str) -> Self {
        Self {
            items: Vec::new(),
            tab: Group::Spam,
            picked_tab: false,
            cursor: 0,
            scroll: 0,
            mode: Mode::Browse,
            loaded: false,
            scanning: true,
            deleting: None,
            deleted: 0,
            reported: 0,
            message: None,
            threshold,
            model: model.to_owned(),
            started: Instant::now(),
            quit: false,
        }
    }

    fn run(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        backend: &impl Backend,
        tx: &Sender<Event>,
        rx: &Receiver<Event>,
    ) -> Result<()> {
        while !self.quit {
            while let Ok(event) = rx.try_recv() {
                self.receive(event);
            }
            terminal.draw(|frame| self.draw(frame))?;
            let busy = self.scanning || self.deleting.is_some();
            if event::poll(Duration::from_millis(if busy { 33 } else { 250 }))?
                && let Input::Key(key) = event::read()?
                && key.kind != KeyEventKind::Release
            {
                self.key(key, backend, tx);
            }
        }
        Ok(())
    }

    fn receive(&mut self, event: Event) {
        match event {
            Event::Loaded(threads) => {
                self.loaded = true;
                self.items = threads
                    .into_iter()
                    .map(|thread| Item {
                        thread,
                        verdict: None,
                        hold: None,
                        group: None,
                        marked: false,
                        deleting: false,
                        gone: false,
                        error: None,
                    })
                    .collect();
            }
            Event::Scored(index, verdict) => {
                let selected = self.selected();
                let item = &mut self.items[index];
                item.group = Some(match &verdict {
                    Ok(v) => {
                        let (group, hold) = decide(&item.thread, v, self.threshold);
                        item.hold = hold;
                        item.marked = group.is_deleted();
                        group
                    }
                    Err(_) => Group::Review,
                });
                item.verdict = Some(verdict);
                if let Some(at) = selected.and_then(|s| self.visible().iter().position(|i| *i == s)) {
                    self.cursor = at;
                }
            }
            Event::ScanDone => {
                self.scanning = false;
                if !self.picked_tab && self.visible().is_empty() {
                    self.tab = Group::ALL.into_iter().find(|g| self.count(*g) > 0).unwrap_or(Group::Spam);
                }
                if let Some(error) = self.items.iter().find_map(|i| i.verdict.as_ref()?.as_ref().err()) {
                    self.message = Some((format!("Some conversations have no score: {error:#}"), RED));
                }
            }
            Event::Deleting(index) => self.items[index].deleting = true,
            Event::Deleted(index, result) => {
                if let Some((done, _)) = &mut self.deleting {
                    *done += 1;
                }
                let item = &mut self.items[index];
                item.deleting = false;
                item.marked = false;
                match result {
                    Ok(done) => {
                        item.gone = true;
                        self.deleted += 1;
                        self.reported += usize::from(matches!(done, Done::Deleted { reported: true, .. }));
                    }
                    Err(error) => item.error = Some(format!("{error:#}")),
                }
                self.clamp();
            }
            Event::DeleteDone => {
                self.deleting = None;
                let failed = self.items.iter().filter(|i| i.error.is_some()).count();
                self.message = Some(match failed {
                    0 => (format!("{} deleted, {} reported to Apple", self.deleted, self.reported), JADE),
                    n => (format!("{} failed. Select one to see why", plural(n, "deletion")), RED),
                });
            }
            Event::Failed(error) => {
                self.scanning = false;
                self.deleting = None;
                self.loaded = true;
                self.items.iter_mut().for_each(|i| i.deleting = false);
                self.message = Some((error, RED));
            }
        }
    }

    fn visible(&self) -> Vec<usize> {
        let mut list: Vec<usize> = (0..self.items.len())
            .filter(|i| self.items[*i].group == Some(self.tab) && !self.items[*i].gone)
            .collect();
        list.sort_by_key(|i| (std::cmp::Reverse(self.items[*i].score()), *i));
        list
    }

    fn selected(&self) -> Option<usize> {
        self.visible().get(self.cursor).copied()
    }

    fn count(&self, tab: Group) -> usize {
        self.items.iter().filter(|i| i.group == Some(tab) && !i.gone).count()
    }

    fn marked(&self) -> usize {
        self.items.iter().filter(|i| i.marked && !i.gone).count()
    }

    fn clamp(&mut self) {
        self.cursor = self.cursor.min(self.visible().len().saturating_sub(1));
    }

    fn go(&mut self, tab: Group) {
        self.tab = tab;
        self.picked_tab = true;
        self.cursor = 0;
        self.scroll = 0;
    }

    fn step(&mut self, by: isize) {
        self.cursor = self.cursor.saturating_add_signed(by);
        self.scroll = 0;
        self.clamp();
    }

    fn key(&mut self, key: KeyEvent, backend: &impl Backend, tx: &Sender<Event>) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        match self.mode {
            Mode::Help => self.mode = Mode::Browse,
            Mode::Confirm => {
                self.mode = Mode::Browse;
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.delete(backend, tx);
                }
            }
            Mode::Browse => self.browse(key.code, backend),
        }
    }

    fn browse(&mut self, code: KeyCode, backend: &impl Backend) {
        let at = self.tab as usize;
        let count = Group::ALL.len();
        self.message = None;
        match code {
            KeyCode::Char('q') | KeyCode::Esc if self.deleting.is_none() => self.quit = true,
            KeyCode::Char('q') | KeyCode::Esc => {
                self.message = Some(("Wait for the deletion to end, or press ctrl-c".into(), GOLD));
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('j') | KeyCode::Down => self.step(1),
            KeyCode::Char('k') | KeyCode::Up => self.step(-1),
            KeyCode::Char('g') | KeyCode::Home => self.step(isize::MIN + 1),
            KeyCode::Char('G') | KeyCode::End => self.step(self.items.len() as isize),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(5),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(5),
            KeyCode::Tab | KeyCode::Char('l') | KeyCode::Right => self.go(Group::ALL[(at + 1) % count]),
            KeyCode::BackTab | KeyCode::Char('h') | KeyCode::Left => {
                self.go(Group::ALL[(at + count - 1) % count])
            }
            KeyCode::Char(c @ '1'..='6') => self.go(Group::ALL[c as usize - '1' as usize]),
            _ if self.deleting.is_some() => {}
            KeyCode::Char(' ' | 'd') => {
                if let Some(index) = self.selected() {
                    self.items[index].marked ^= true;
                    self.step(1);
                }
            }
            KeyCode::Char('a') => {
                let list = self.visible();
                let all = list.iter().all(|i| self.items[*i].marked);
                list.into_iter().for_each(|i| self.items[i].marked = !all);
            }
            KeyCode::Char('s') => {
                if let Some(index) = self.selected() {
                    let handle = self.items[index].thread.handle.clone();
                    self.message = Some(match backend.keep(&handle) {
                        Ok(()) => {
                            self.items[index].group = None;
                            self.items[index].marked = false;
                            (format!("{} is safe from now on", text::pretty_handle(&handle)), JADE)
                        }
                        Err(error) => (format!("{error:#}"), RED),
                    });
                    self.clamp();
                }
            }
            KeyCode::Enter if self.scanning => {
                self.message = Some(("Wait for the scan to end".into(), GOLD));
            }
            KeyCode::Enter if self.marked() == 0 => {
                self.message = Some(("Nothing is marked. Press space to mark a conversation".into(), GOLD));
            }
            KeyCode::Enter => self.mode = Mode::Confirm,
            _ => {}
        }
    }

    fn delete(&mut self, backend: &impl Backend, tx: &Sender<Event>) {
        let mut batch = Vec::new();
        for (index, item) in self.items.iter_mut().enumerate().filter(|(_, i)| i.marked && !i.gone) {
            item.error = None;
            let (verdict, report) = (item.scored().cloned(), item.report());
            batch.push(Job { index, thread: item.thread.clone(), verdict, report });
        }
        self.message = None;
        self.deleting = Some((0, batch.len()));
        backend.delete(batch, tx.clone());
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [header, progress, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .areas(frame.area().inner(ratatui::layout::Margin::new(1, 0)));
        self.draw_header(frame, header);
        self.draw_progress(frame, progress);
        let wide = body.width >= 90;
        let [list, detail] = if wide {
            Layout::horizontal([Constraint::Percentage(46), Constraint::Percentage(54)])
                .spacing(1)
                .areas(body)
        } else {
            Layout::vertical([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(body)
        };
        self.draw_list(frame, list);
        self.draw_detail(frame, detail);
        self.draw_footer(frame, footer);
        match self.mode {
            Mode::Confirm => self.draw_confirm(frame),
            Mode::Help => draw_help(frame),
            Mode::Browse => {}
        }
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let mut spans = vec![Span::styled("⚔ ", Style::new().fg(RED))];
        spans.extend(gradient("spamurai", RED, GOLD));
        spans.push("   ".into());
        for group in Group::ALL {
            let (name, color) = style(group);
            let count = self.count(group);
            let label = if area.width >= 100 || group == self.tab {
                format!(" {name} {count} ")
            } else {
                format!(" {} {count} ", &name[..1])
            };
            spans.push(if group == self.tab {
                Span::styled(label, Style::new().fg(ON_ACCENT).bg(color).add_modifier(Modifier::BOLD))
            } else {
                Span::styled(label, Style::new().fg(if count == 0 { FAINT } else { color }))
            });
            spans.push(" ".into());
        }
        frame.render_widget(Line::from(spans), area);
        if area.width >= 80 {
            let [_, right] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(self.model.len() as u16)])
                    .areas(area);
            frame.render_widget(Line::styled(self.model.as_str(), Style::new().fg(MUTED)), right);
        }
    }

    fn draw_progress(&self, frame: &mut Frame, area: Rect) {
        let width = area.width as usize;
        let (done, total) = match self.deleting {
            Some(state) => state,
            None if self.scanning => {
                (self.items.iter().filter(|i| i.verdict.is_some()).count(), self.items.len())
            }
            None => {
                frame.render_widget(Line::styled("─".repeat(width), Style::new().fg(FAINT)), area);
                return;
            }
        };
        // The bright spot is the glint of a blade that runs along the finished part.
        let filled = (width * done).checked_div(total).unwrap_or(width);
        let glint = (self.started.elapsed().as_millis() / 9) as usize % (width + 24);
        let spans: Vec<Span> = (0..width)
            .map(|x| {
                let base = if x < filled { blend(RED, GOLD, x as f32 / width.max(1) as f32) } else { FAINT };
                let near = 1.0 - (x.abs_diff(glint) as f32 / 9.0).min(1.0);
                Span::styled(
                    if x < filled { "━" } else { "─" },
                    Style::new().fg(blend(base, INK, near * 0.8)),
                )
            })
            .collect();
        frame.render_widget(Line::from(spans), area);
    }

    fn draw_list(&self, frame: &mut Frame, area: Rect) {
        let color = style(self.tab).1;
        let visible = self.visible();
        let block = panel(color);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if visible.is_empty() {
            let text = match (self.loaded, self.scanning, self.tab) {
                (false, ..) => "Reading Messages",
                (_, true, _) => "Scoring",
                _ => "Nothing here",
            };
            center(frame, inner, text);
            return;
        }
        let width = inner.width as usize;
        let rows: Vec<ListItem> = visible
            .iter()
            .map(|index| {
                let item = &self.items[*index];
                let (mark, mark_color) = if item.deleting {
                    (["◐", "◓", "◑", "◒"][(self.started.elapsed().as_millis() / 120) as usize % 4], RED)
                } else if item.error.is_some() {
                    ("!", RED)
                } else if item.marked {
                    ("✗", RED)
                } else {
                    ("·", FAINT)
                };
                let age = text::age(item.thread.last_unix());
                let score = item.score().map_or("  ?".into(), |s| format!("{s:>3}"));
                let name = crate::clip(&text::pretty_handle(&item.thread.handle), width.saturating_sub(16));
                let used = 2 + unicode_width::UnicodeWidthStr::width(name.as_str()) + age.len() + 5;
                let name_style = Style::new().fg(INK).add_modifier(if item.deleting {
                    Modifier::CROSSED_OUT
                } else {
                    Modifier::BOLD
                });
                let summary = match &item.verdict {
                    Some(Ok(v)) => v.summary.clone(),
                    Some(Err(_)) => "No score".into(),
                    None => String::new(),
                };
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(
                            format!("{mark} "),
                            Style::new().fg(mark_color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(name, name_style),
                        " ".repeat(width.saturating_sub(used)).into(),
                        Span::styled(age, Style::new().fg(MUTED)),
                        Span::styled(
                            format!("  {score}"),
                            Style::new().fg(heat(item.score())).add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::styled(
                        format!("  {}", crate::clip(&summary, width.saturating_sub(2))),
                        Style::new().fg(MUTED),
                    ),
                ])
            })
            .collect();
        let mut state = ListState::default().with_selected(Some(self.cursor));
        frame.render_stateful_widget(
            List::new(rows).highlight_style(Style::new().bg(RAISED)),
            inner,
            &mut state,
        );
    }

    fn draw_detail(&mut self, frame: &mut Frame, area: Rect) {
        let block = panel(FAINT).padding(Padding::horizontal(1));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let Some(item) = self.selected().map(|i| &self.items[i]) else {
            return;
        };
        let thread = &item.thread;
        let mut lines = vec![Line::styled(
            text::pretty_handle(&thread.handle),
            Style::new().fg(INK).add_modifier(Modifier::BOLD),
        )];
        let mut facts = vec![thread.service.clone(), plural(thread.total, "message")];
        facts.push(match thread.folder {
            Folder::Main => "Messages".into(),
            Folder::Unknown => "Unknown Senders".into(),
            Folder::Spam => "Spam".into(),
        });
        lines.push(Line::styled(facts.join("  ·  "), Style::new().fg(MUTED)));
        lines.push(Line::default());
        if let Some(error) = &item.error {
            lines.push(Line::styled(format!("Not deleted: {error}"), Style::new().fg(RED)));
            lines.push(Line::default());
        }
        match &item.verdict {
            Some(Ok(v)) => {
                lines.push(meter(v.spam_probability, inner.width as usize));
                lines.push(Line::styled(
                    v.category.replace('_', " "),
                    Style::new().fg(heat(Some(v.spam_probability))),
                ));
                if let Some(hold) = item.hold {
                    lines.push(Line::styled(format!("Held for review: {hold}"), Style::new().fg(GOLD)));
                }
                lines.push(Line::default());
                for signal in &v.signals {
                    lines.push(Line::from(vec![
                        Span::styled("› ", Style::new().fg(RED)),
                        Span::styled(signal.clone(), Style::new().fg(MUTED)),
                    ]));
                }
            }
            Some(Err(error)) => lines.push(Line::styled(format!("{error:#}"), Style::new().fg(RED))),
            None => {}
        }
        for message in &thread.messages {
            lines.push(Line::default());
            let who = if message.from_me { "You, " } else { "" };
            lines.push(Line::styled(format!("{who}{}", text::when(message.unix)), Style::new().fg(FAINT)));
            let color = if message.from_me { MUTED } else { INK };
            for part in text::display(&message.text).lines() {
                lines.push(Line::styled(part.to_owned(), Style::new().fg(color)));
            }
            if message.attachment {
                lines.push(Line::styled("[attachment]", Style::new().fg(MUTED)));
            }
        }
        let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
        let height = paragraph.line_count(inner.width) as u16;
        self.scroll = self.scroll.min(height.saturating_sub(inner.height));
        frame.render_widget(paragraph.scroll((self.scroll, 0)), inner);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        let left = if let Some((text, color)) = &self.message {
            Line::styled(crate::clip(&text::one_line(text), area.width as usize), Style::new().fg(*color))
        } else if let Some((done, total)) = self.deleting {
            Line::styled(format!("Deleting {} of {total}", (done + 1).min(total)), Style::new().fg(RED))
        } else {
            let marked = self.marked();
            let delete = format!("delete {marked} marked");
            let keys = [
                ("space", "mark"),
                ("s", "safe sender"),
                ("enter", delete.as_str()),
                ("tab", "next list"),
                ("?", "help"),
                ("q", "quit"),
            ];
            Line::from(
                keys.iter()
                    .flat_map(|(key, what)| {
                        [
                            Span::styled(*key, Style::new().fg(GOLD).add_modifier(Modifier::BOLD)),
                            Span::styled(format!(" {what}   "), Style::new().fg(MUTED)),
                        ]
                    })
                    .collect::<Vec<_>>(),
            )
        };
        frame.render_widget(left, area);
    }

    fn draw_confirm(&self, frame: &mut Frame) {
        let marked = self.marked();
        let reports = self.items.iter().filter(|i| i.marked && !i.gone && i.report()).count();
        let report = match reports {
            0 => "Nothing will be reported to Apple.".to_owned(),
            n => format!("{n} will be reported to Apple as spam."),
        };
        let lines = vec![
            Line::styled(
                format!("Delete {} from all your devices?", plural(marked, "conversation")),
                Style::new().fg(INK).add_modifier(Modifier::BOLD),
            ),
            Line::styled(report, Style::new().fg(MUTED)),
            Line::default(),
            Line::from(vec![
                Span::styled(" y ", Style::new().fg(ON_ACCENT).bg(RED).add_modifier(Modifier::BOLD)),
                Span::styled(" Delete    ", Style::new().fg(INK)),
                Span::styled(" any key ", Style::new().fg(INK).bg(FAINT)),
                Span::styled(" Cancel", Style::new().fg(MUTED)),
            ]),
        ];
        popup(frame, lines, 54, RED);
    }
}

fn draw_help(frame: &mut Frame) {
    let keys = [
        ("j k", "move"),
        ("tab", "next list"),
        ("space", "mark or unmark for deletion"),
        ("a", "mark or unmark the whole list"),
        ("s", "safe sender, never check again"),
        ("enter", "delete everything that is marked"),
        ("pgup pgdn", "scroll the message"),
        ("q", "quit"),
    ];
    let lines = keys
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(format!("{key:<11}"), Style::new().fg(GOLD).add_modifier(Modifier::BOLD)),
                Span::styled(*what, Style::new().fg(INK)),
            ])
        })
        .collect();
    popup(frame, lines, 50, GOLD);
}

fn popup(frame: &mut Frame, lines: Vec<Line>, width: u16, color: Color) {
    let area = frame.area();
    let [column] =
        Layout::horizontal([Constraint::Length(width.min(area.width))]).flex(Flex::Center).areas(area);
    let [area] =
        Layout::vertical([Constraint::Length(lines.len() as u16 + 4)]).flex(Flex::Center).areas(column);
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(panel(color).padding(Padding::new(2, 2, 1, 1))), area);
}

fn panel(color: Color) -> Block<'static> {
    Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(color))
}

fn center(frame: &mut Frame, area: Rect, text: &str) {
    let [middle] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(area);
    frame.render_widget(Line::styled(text, Style::new().fg(MUTED)).alignment(Alignment::Center), middle);
}

fn meter(score: u8, width: usize) -> Line<'static> {
    let bar = width.saturating_sub(5).min(40);
    let filled = (bar * score as usize).div_ceil(100);
    let mut spans: Vec<Span> = (0..bar)
        .map(|x| {
            let color = if x < filled { heat(Some((100 * x / bar.max(1)) as u8)) } else { FAINT };
            Span::styled(if x < filled { "█" } else { "░" }, Style::new().fg(color))
        })
        .collect();
    spans.push(Span::styled(
        format!(" {score}"),
        Style::new().fg(heat(Some(score))).add_modifier(Modifier::BOLD),
    ));
    Line::from(spans)
}

fn heat(score: Option<u8>) -> Color {
    match score {
        None => MUTED,
        Some(s) if s < 50 => blend(JADE, GOLD, s as f32 / 50.0),
        Some(s) => blend(GOLD, RED, (s as f32 - 50.0) / 45.0),
    }
}

fn gradient(text: &str, from: Color, to: Color) -> Vec<Span<'static>> {
    let last = text.chars().count().saturating_sub(1).max(1) as f32;
    text.chars()
        .enumerate()
        .map(|(i, c)| {
            let style = Style::new().fg(blend(from, to, i as f32 / last)).add_modifier(Modifier::BOLD);
            Span::styled(c.to_string(), style)
        })
        .collect()
}

fn blend(from: Color, to: Color, amount: f32) -> Color {
    let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (from, to) else {
        return to;
    };
    let t = amount.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t) as u8;
    Color::Rgb(mix(r1, r2), mix(g1, g2), mix(b1, b2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn scanned() -> App {
        let mut app = App::new(DEFAULT_THRESHOLD, "demo");
        let (threads, verdicts): (Vec<_>, Vec<_>) = Demo::data().into_iter().unzip();
        app.receive(Event::Loaded(threads));
        for (i, v) in verdicts.into_iter().enumerate() {
            app.receive(Event::Scored(i, Ok(v)));
        }
        app.receive(Event::ScanDone);
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        let (tx, _rx) = channel();
        app.key(KeyEvent::new(code, KeyModifiers::NONE), &Demo, &tx);
    }

    #[test]
    fn everything_but_review_starts_marked() {
        let app = scanned();
        assert_eq!(Group::ALL.map(|g| app.count(g)), [4, 1, 1, 1, 2, 0]);
        assert_eq!(app.marked(), 7);
    }

    #[test]
    fn deletion_needs_an_explicit_yes() {
        let mut app = scanned();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert!(app.deleting.is_none());
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.deleting, Some((0, 7)));
    }

    #[test]
    fn a_failed_deletion_stays_in_the_list() {
        let mut app = scanned();
        app.receive(Event::Deleted(0, Err(anyhow::anyhow!("no dialog"))));
        app.receive(Event::Deleted(1, Ok(Done::Deleted { reported: true, all_devices: true })));
        assert_eq!((app.count(Group::Spam), app.deleted, app.reported), (3, 1, 1));
    }

    #[test]
    fn draws_at_any_size() {
        for (w, h) in [(20, 6), (60, 20), (140, 40), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            for mode in [Mode::Browse, Mode::Confirm, Mode::Help] {
                let mut app = scanned();
                app.mode = mode;
                terminal.draw(|f| app.draw(f)).unwrap();
            }
        }
    }
}
