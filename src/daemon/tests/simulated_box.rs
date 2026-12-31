//! An agent's input box in memory, behind a fake herdr that can lag, refuse,
//! time out and ignore, and the preview's erase run against it.
//!
//! The box wraps, trims and scrolls the way Claude Code 2.1.358 was measured to
//! on 2026-12-28.

use super::*;
use crate::delivery::{Deliverer, DeliveryError, Timing};
use std::sync::atomic::AtomicUsize;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

const PANE: &str = "w1:p1";
const FINAL: &str = "the final words";
const DEL: char = '\u{7f}';
const PERSON: &str = "PERSON ";

/// The keys that move the cursor by one character.
const LEFT: &str = "\u{1b}[D";
const RIGHT: &str = "\u{1b}[C";

/// What a pane shows and what was typed into it.
#[derive(Clone)]
pub(super) struct Screen {
    /// The text ahead of the cursor.
    pub(super) text: String,
    /// The text behind it.
    behind: String,
    width: usize,
    height: usize,
    /// The lines above the prompt of a shell, which has no box.
    shell: Option<String>,
    /// The upper frame line scrolls away with the text above it.
    frameless: bool,
}

impl Screen {
    pub(super) fn new(text: &str, width: usize, height: usize) -> Self {
        Self {
            text: text.to_string(),
            behind: String::new(),
            width,
            height,
            shell: None,
            frameless: false,
        }
    }

    /// Types `keys`: U+007F takes the last grapheme away, and a long text that
    /// arrives at once is folded.
    pub(super) fn type_in(&mut self, keys: &str) {
        if self.shell.is_none() && !keys.contains(DEL) && keys.chars().count() > 800 {
            self.text.push_str("[Pasted text #1]");
            return;
        }
        let mut rest = keys;
        while let Some(key) = [LEFT, RIGHT]
            .into_iter()
            .find(|arrow| rest.starts_with(arrow))
            .or_else(|| rest.graphemes(true).next())
        {
            rest = &rest[key.len()..];
            let last = self.text.grapheme_indices(true).next_back();
            let kept = last.map_or(0, |(at, _)| at);
            if key == LEFT {
                self.behind = self.text[kept..].to_string() + &self.behind;
                self.text = self.text[..kept].to_string();
            } else if key == RIGHT {
                let next = self.behind.graphemes(true).next().map_or(0, str::len);
                self.text.push_str(&self.behind[..next]);
                self.behind = self.behind[next..].to_string();
            } else if key.starts_with(DEL) {
                self.text = self.text[..kept].to_string();
            } else {
                // A letter and its mark become one character.
                self.text.push_str(&key.replace("e\u{301}", "é"));
            }
        }
    }

    /// Everything in the box.
    fn whole(&self) -> String {
        format!("{}{}", self.text, self.behind)
    }

    /// The box's lines. A word that does not fit goes to the next line, one
    /// longer than a line is cut, and a space behind a full line takes up the
    /// first column of the next. Spaces at the start of a wrapped line do not
    /// show.
    fn rows(&self) -> Vec<String> {
        let columns = |text: &str| text.graphemes(true).map(box_wide).sum::<usize>();
        let wide = box_wide;
        let width = self.width;
        let mut shown = Vec::new();
        for line in self.whole().split('\n') {
            let mut rows = vec![String::new()];
            for (at, word) in line.split(' ').enumerate() {
                let mut used = columns(&rows[rows.len() - 1]);
                if at > 0 {
                    if used >= width {
                        rows.push(String::new());
                        used = 0;
                    }
                    rows.last_mut().expect("a line").push(' ');
                    used += 1;
                }
                let long = columns(word);
                let cut_here = 1 + (long + used).saturating_sub(width + 1) / width;
                let fits_better_below = long > width && (long - 1) / width < cut_here;
                if fits_better_below
                    || (long <= width && long > 0 && used > 0 && used + long > width)
                {
                    rows.push(String::new());
                }
                for key in word.graphemes(true) {
                    if columns(&rows[rows.len() - 1]) + wide(key) > width {
                        rows.push(String::new());
                    }
                    rows.last_mut().expect("a line").push_str(key);
                }
            }
            for (at, row) in rows.into_iter().enumerate() {
                shown.push(if at == 0 {
                    row
                } else {
                    row.trim_start().to_string()
                });
            }
        }
        shown
    }

    /// What `herdr pane read` prints.
    pub(super) fn draw(&self) -> String {
        if let Some(above) = &self.shell {
            return format!("{above}$ {}\n", self.whole().trim_end());
        }
        let bar = "─".repeat(self.width + 4);
        let mut rows = self.rows();
        if self.whole().is_empty() {
            rows = vec!["Try \"edit <filepath> to…\"".to_string()];
        }
        let hidden = rows.len().saturating_sub(self.height);
        // The conversation above holds the box's own words.
        let mut lines = vec![format!("● {PREVIEW}"), format!("  {BEFORE}{PREVIEW}")];
        if hidden == 0 {
            lines.push(format!("{}── my-session ─", "─".repeat(self.width - 11)));
        } else if self.frameless {
            lines.clear();
        } else {
            lines.push(format!(
                "─── ↑ {hidden} more {}",
                "─".repeat(self.width - 9)
            ));
        }
        for (at, row) in rows.iter().enumerate().skip(hidden) {
            let indent = if at == 0 { "❯\u{a0}" } else { "  " };
            lines.push(format!("{indent}{row}").trim_end().to_string());
        }
        lines.extend([bar, "  ⏸ manual mode on".to_string(), String::new()]);
        lines.join("\n")
    }
}

/// What the fake herdr does with a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Take,
    /// The person's keys follow so closely that the box shows both at once.
    TakeWith(&'static str),
    /// The pane's queue is full.
    Refuse,
    /// Answers ok, and the box never sees it.
    Ignore,
    TimeOutTaken,
    TimeOutLost,
}

type Policy = Box<dyn FnMut(&str) -> Verdict + Send>;
type Lag = Box<dyn FnMut(&str) -> u64 + Send>;

/// The pane, its herdr and the person at the keyboard.
struct Desk {
    dir: std::path::PathBuf,
    root: Arc<Mutex<Screen>>,
    screens: Arc<Mutex<std::collections::BTreeMap<String, Arc<Mutex<Screen>>>>>,
    /// Keys on their way to the box, each with its pane and the milliseconds
    /// it takes.
    queue: Mutex<mpsc::Sender<(u64, String, String)>>,
    pending: Arc<AtomicUsize>,
    lag: Mutex<Lag>,
    policy: Mutex<Policy>,
    /// What was sent, and `PERSON` with what the person typed in between.
    calls: Mutex<Vec<String>>,
    /// The word the person types behind the so-manyeth call from now on.
    word: Mutex<Option<(usize, String, String)>>,
    toasts: Mutex<Vec<String>>,
    submitted: Mutex<Vec<String>>,
}

fn held<T: ?Sized>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn pane_file(dir: &std::path::Path, pane: &str, kind: &str) -> std::path::PathBuf {
    if pane == PANE {
        dir.join(kind)
    } else {
        dir.join(format!("{kind}-{pane}"))
    }
}

fn paint(dir: &std::path::Path, pane: &str, screen: &Screen) {
    let next = pane_file(dir, pane, "next");
    std::fs::write(&next, screen.draw()).expect("draw the screen");
    std::fs::rename(next, pane_file(dir, pane, "screen")).expect("show the screen");
}

fn offscreen_draw() -> String {
    "● Opus 5.6 · API Usage Billing\n  transcript line\n  esc to cancel · ctrl+o to expand\n"
        .to_string()
}

fn field_draw(text: &str) -> String {
    format!("● Opus 5.6 · API Usage Billing\n⌕ {text}\n  esc to cancel · enter to search\n")
}

fn field_type(text: &str, keys: &str) -> String {
    let mut out = text.to_string();
    for key in keys.graphemes(true) {
        if key.starts_with(DEL) {
            if let Some((at, _)) = out.grapheme_indices(true).next_back() {
                out = out[..at].to_string();
            }
        } else if !key.chars().any(char::is_control) {
            out.push_str(key);
        }
    }
    out
}

impl Desk {
    fn new(screen: Screen) -> Arc<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("herdr-voice-desk-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        paint(&dir, PANE, &screen);
        let mut screens = std::collections::BTreeMap::new();
        let root = Arc::new(Mutex::new(screen));
        screens.insert(PANE.to_string(), Arc::clone(&root));
        let screens = Arc::new(Mutex::new(screens));
        let pending = Arc::new(AtomicUsize::new(0));
        let (queue, keys) = mpsc::channel::<(u64, String, String)>();
        thread::spawn({
            let (screens, pending) = (Arc::clone(&screens), Arc::clone(&pending));
            let dir = dir.clone();
            move || {
                for (wait, pane, keys) in keys {
                    thread::sleep(Duration::from_millis(wait));
                    let hide = pane_file(&dir, &pane, "hide");
                    let hidden = std::fs::read_to_string(&hide)
                        .ok()
                        .and_then(|n| n.trim().parse::<usize>().ok())
                        .is_some_and(|n| n > 0);
                    if hidden {
                        let field = pane_file(&dir, &pane, "field");
                        if let Ok(text) = std::fs::read_to_string(&field) {
                            let text = field_type(&text, &keys);
                            std::fs::write(&field, &text).expect("field");
                            std::fs::write(pane_file(&dir, &pane, "noinput"), field_draw(&text))
                                .expect("draw hidden screen");
                        }
                    } else {
                        let screen = held(&screens).get(&pane).cloned();
                        if let Some(screen) = screen {
                            let mut screen = held(&screen);
                            screen.type_in(&keys);
                            paint(&dir, &pane, &screen);
                        }
                    }
                    pending.fetch_sub(1, Ordering::SeqCst);
                }
            }
        });
        Arc::new(Self {
            dir,
            root,
            screens,
            queue: Mutex::new(queue),
            pending,
            lag: Mutex::new(Box::new(|_| 0)),
            policy: Mutex::new(Box::new(|_| Verdict::Take)),
            calls: Mutex::default(),
            word: Mutex::default(),
            toasts: Mutex::default(),
            submitted: Mutex::default(),
        })
    }

    fn add_pane(&self, pane: &str, screen: Screen) {
        paint(&self.dir, pane, &screen);
        held(&self.screens).insert(pane.to_string(), Arc::new(Mutex::new(screen)));
    }

    fn screen_of(&self, pane: &str) -> Arc<Mutex<Screen>> {
        held(&self.screens)
            .get(pane)
            .cloned()
            .expect("a pane's screen")
    }

    /// Whoever types, the keys go through the pane's one queue.
    fn press(&self, keys: &str) {
        self.press_on(PANE, keys);
    }

    fn press_on(&self, pane: &str, keys: &str) {
        let wait = (held(&self.lag))(keys);
        self.pending.fetch_add(1, Ordering::SeqCst);
        held(&self.queue)
            .send((wait, pane.to_string(), keys.to_string()))
            .expect("the box runs");
    }

    fn settle(&self) {
        while self.pending.load(Ordering::SeqCst) > 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }

    fn text(&self) -> String {
        self.text_of(PANE)
    }

    fn text_of(&self, pane: &str) -> String {
        self.settle();
        let screen = self.screen_of(pane);
        let text = held(&screen).whole();
        text
    }

    fn edit(&self, change: impl FnOnce(&mut Screen)) {
        self.edit_of(PANE, change);
    }

    fn edit_of(&self, pane: &str, change: impl FnOnce(&mut Screen)) {
        self.settle();
        let screen = self.screen_of(pane);
        let mut guard = held(&screen);
        change(&mut guard);
        paint(&self.dir, pane, &guard);
    }

    /// How many erases of more than a marker were sent.
    fn erases(&self) -> usize {
        let erases = |keys: &&String| keys.matches(DEL).count() > 1;
        held(&self.calls).iter().filter(erases).count()
    }

    fn person_after(&self, calls: usize, word: &str) {
        *held(&self.word) = Some((calls, PANE.to_string(), word.to_string()));
    }

    /// The box can be read so many times more.
    fn vanish_after(&self, reads: usize) {
        std::fs::write(pane_file(&self.dir, PANE, "reads"), reads.to_string())
            .expect("limit the reads");
    }

    /// The next so many reads fail, as a herdr that cannot read the pane.
    fn fail_reads_for(&self, reads: usize) {
        std::fs::write(pane_file(&self.dir, PANE, "failreads"), reads.to_string())
            .expect("fail the reads");
    }

    fn hide_after(&self, reads: usize) {
        let noinput = pane_file(&self.dir, PANE, "noinput");
        for kind in ["field", "hide"] {
            drop(std::fs::remove_file(pane_file(&self.dir, PANE, kind)));
        }
        std::fs::write(&noinput, offscreen_draw()).expect("draw hidden screen");
        std::fs::write(pane_file(&self.dir, PANE, "hideafter"), reads.to_string())
            .expect("hide after");
    }
    /// The next so many reads show a screen without an input box; the one
    /// after shows the box again.
    fn hide_for(&self, reads: usize) {
        self.hide_on(PANE, reads, false);
    }

    /// The same, with a text field on the screen that takes what is typed.
    fn hide_field_for(&self, reads: usize) {
        self.hide_on(PANE, reads, true);
    }

    fn hide_on(&self, pane: &str, reads: usize, field: bool) {
        let field_file = pane_file(&self.dir, pane, "field");
        let noinput = pane_file(&self.dir, pane, "noinput");
        if field {
            std::fs::write(&field_file, "").expect("field");
            std::fs::write(&noinput, field_draw("")).expect("draw hidden screen");
        } else {
            drop(std::fs::remove_file(&field_file));
            std::fs::write(&noinput, offscreen_draw()).expect("draw hidden screen");
        }
        std::fs::write(pane_file(&self.dir, pane, "hide"), reads.to_string())
            .expect("hide the box");
    }

    /// The box shows again at once.
    fn show_box(&self) {
        self.show_box_on(PANE);
    }

    fn show_box_on(&self, pane: &str) {
        for kind in ["hide", "field", "hideafter"] {
            drop(std::fs::remove_file(pane_file(&self.dir, pane, kind)));
        }
    }

    /// The pane is closed: every read answers pane_not_found.
    fn close_pane(&self) {
        std::fs::write(pane_file(&self.dir, PANE, "gone"), b"1").expect("close the pane");
    }

    fn is_gone(&self, pane: &str) -> bool {
        pane_file(&self.dir, pane, "gone").exists()
    }

    fn field_text(&self, pane: &str) -> String {
        std::fs::read_to_string(pane_file(&self.dir, pane, "field")).unwrap_or_default()
    }

    fn hidden(&self) -> bool {
        std::fs::read_to_string(pane_file(&self.dir, PANE, "hide"))
            .ok()
            .and_then(|n| n.trim().parse::<usize>().ok())
            .is_some_and(|n| n > 0)
    }

    /// How many times herdr read the box.
    fn reads(&self) -> usize {
        std::fs::read(self.dir.join("readlog")).map_or(0, |log| log.len())
    }

    fn policy(&self, policy: impl FnMut(&str) -> Verdict + Send + 'static) {
        *held(&self.policy) = Box::new(policy);
    }

    fn lag(&self, lag: impl FnMut(&str) -> u64 + Send + 'static) {
        *held(&self.lag) = Box::new(lag);
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.settle();
        std::fs::remove_dir_all(&self.dir).unwrap_or_default();
    }
}

struct DeskHerdr(Arc<Desk>);

impl Deliverer for DeskHerdr {
    fn insert(&self, pane: &str, text: &str) -> Result<(), DeliveryError> {
        if self.0.is_gone(pane) {
            held(&self.0.calls).push(text.to_string());
            return Err(DeliveryError::Rejected("pane_not_found".to_string()));
        }
        let verdict = (held(&self.0.policy))(text);
        held(&self.0.calls).push(text.to_string());
        match verdict {
            Verdict::Take | Verdict::TimeOutTaken => self.0.press_on(pane, text),
            Verdict::TakeWith(keys) => self.0.press_on(pane, &format!("{text}{keys}")),
            Verdict::Refuse | Verdict::Ignore | Verdict::TimeOutLost => {}
        }
        let mut word = held(&self.0.word);
        if let Some((calls, _, _)) = word.as_mut() {
            *calls -= 1;
        }
        if let Some((_, at, word)) = word.take_if(|(calls, _, _)| *calls == 0) {
            held(&self.0.calls).push(format!("{PERSON}{word}"));
            self.0.press_on(&at, &word);
        }
        match verdict {
            Verdict::Take | Verdict::TakeWith(_) | Verdict::Ignore => Ok(()),
            Verdict::Refuse => Err(DeliveryError::Rejected("pane_send_failed".to_string())),
            Verdict::TimeOutTaken | Verdict::TimeOutLost => Err(DeliveryError::TimedOut {
                binary: "herdr".to_string(),
                bound: crate::delivery::BOUND,
            }),
        }
    }
    fn submit(&self, _pane: &str, text: &str) -> Result<(), DeliveryError> {
        held(&self.0.submitted).push(text.to_string());
        Ok(())
    }
    fn notify(&self, title: &str, body: &str) -> Result<(), DeliveryError> {
        held(&self.0.toasts).push(format!("{title}: {body}"));
        Ok(())
    }
}

/// The daemon's preview and delivery at a desk.
struct Rig {
    runtime: Runtime,
    desk: Arc<Desk>,
    journal: Arc<RecordingJournal>,
    /// Whether the pane's agent is Claude Code, whose missing input box the
    /// place rules hold.
    claude: bool,
}

impl Rig {
    fn new(before: &str, width: usize, height: usize) -> Self {
        Self::with(Screen::new(before, width, height), Timing::patient())
    }

    fn with(screen: Screen, timing: Timing) -> Self {
        let desk = Desk::new(screen);
        let herdr = desk.dir.join("herdr");
        let dir = format!("{:?}", desk.dir);
        crate::script_fixture::write_executable(
            &herdr,
            &format!(
                "#!/bin/sh\nd={dir}\nprintf x >> \"$d/readlog\"\np=\"$3\"\n\
                 case \"$p\" in {PANE}) sfx=;; *) sfx=\"-$p\";; esac\n\
                 if [ -f \"$d/gone$sfx\" ]; then printf '%s\\n' \
                 '{{\"error\":{{\"code\":\"pane_not_found\",\"message\":\"pane gone\"}}}}'; exit 1; fi\n\
                 if [ -f \"$d/failreads$sfx\" ]; then read -r n < \"$d/failreads$sfx\"; \
                 if [ \"$n\" -gt 0 ]; then echo $((n - 1)) > \"$d/failreads$sfx.tmp\"; \
                 mv \"$d/failreads$sfx.tmp\" \"$d/failreads$sfx\"; exit 1; fi; fi\n\
                 if [ -f \"$d/reads$sfx\" ]; then read -r n < \"$d/reads$sfx\"; \
                 [ \"$n\" -gt 0 ] || exit 1; echo $((n - 1)) > \"$d/reads$sfx\"; fi\n\
                 if [ -f \"$d/hideafter$sfx\" ]; then read -r n < \"$d/hideafter$sfx\"; \
                 if [ \"$n\" -gt 0 ]; then echo $((n - 1)) > \"$d/hideafter$sfx.tmp\"; \
                 mv \"$d/hideafter$sfx.tmp\" \"$d/hideafter$sfx\"; \
                 else echo 1000000 > \"$d/hide$sfx\"; exec cat \"$d/noinput$sfx\"; fi; fi\n\
                 if [ -f \"$d/hide$sfx\" ]; then read -r n < \"$d/hide$sfx\"; \
                 if [ \"$n\" -gt 0 ]; then echo $((n - 1)) > \"$d/hide$sfx.tmp\"; \
                 mv \"$d/hide$sfx.tmp\" \"$d/hide$sfx\"; \
                 exec cat \"$d/noinput$sfx\"; fi; fi\n\
                 exec cat \"$d/screen$sfx\"\n"
            ),
        );
        let (mut runtime, journal) =
            runtime_reading_back(crate::delivery::tests_support::FakeDeliverer::ok(), true);
        runtime.deliverer = Arc::new(DeskHerdr(Arc::clone(&desk)));
        runtime.herdr_binary = herdr.display().to_string();
        runtime.preview_timing = timing;
        runtime.preview.journal = Arc::new(TestJournal(Arc::clone(&journal)));
        runtime.sentence_case = false;
        runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
            FINAL.to_string()
        ))));
        Self {
            runtime,
            desk,
            journal,
            claude: false,
        }
    }

    fn claude(mut self) -> Self {
        self.claude = true;
        self
    }

    fn agent(&self) -> &'static str {
        if self.claude {
            "claude"
        } else {
            "other"
        }
    }

    /// The key goes down: what `start_preview` does without a recorder.
    fn hold(&self) -> Arc<PreviewSession> {
        self.hold_on(PANE)
    }

    fn hold_on(&self, pane: &str) -> Arc<PreviewSession> {
        new_preview_session(&self.runtime, pane, Some(self.agent()))
    }

    /// The key comes up and recognition fails, so the preview stays.
    fn fail(&self) {
        *held(&self.runtime.hold) = crate::ptt::HoldState::Idle;
    }

    /// The hold ends and its text is delivered.
    fn deliver(&self) -> Reply {
        self.deliver_on(PANE)
    }

    fn deliver_on(&self, pane: &str) -> Reply {
        *held(&self.runtime.hold) = crate::ptt::HoldState::Ending(crate::ptt::Hold {
            target: pane.to_string(),
            cwd: None,
            agent: None,
            tab: None,
            began: 0,
            last_poke: 400,
            pokes: 2,
            end_press: None,
            cancelled: false,
        });
        let reply = self.take_on(pane);
        *held(&self.runtime.hold) = crate::ptt::HoldState::Idle;
        reply
    }

    fn take(&self) -> Reply {
        self.take_on(PANE)
    }

    fn take_on(&self, pane: &str) -> Reply {
        let mut take = take_for_recording("unused");
        take.target = pane.to_string();
        take.agent = Some(self.agent().to_string());
        take.path = self.desk.dir.join(if pane == PANE {
            "take.wav".to_string()
        } else {
            format!("take-{pane}.wav")
        });
        std::fs::write(&take.path, b"sound").expect("write the take");
        let reply = transcribe_take(&self.runtime, &take, "").0;
        if matches!(reply, Reply::Error(_)) {
            assert!(take.path.exists(), "the take is kept");
            assert!(!held(&self.desk.toasts).is_empty(), "a toast says so");
        }
        reply
    }

    /// Like `deliver`, with `FINAL`. A refused text has to be reachable.
    fn finish(&self) -> Reply {
        self.reachable(self.deliver())
    }

    /// A `dictate` take without a preview of its own.
    fn dictate(&self) -> Reply {
        self.reachable(self.take())
    }

    fn reachable(&self, reply: Reply) -> Reply {
        if let Reply::Error(why) = &reply {
            assert!(why.contains(FINAL), "the reply holds the text: {why}");
            let lines = journalled(&self.journal);
            for start in [format!("delivering: {FINAL}"), "delivery failed:".into()] {
                assert!(
                    lines.iter().any(|line| line.starts_with(&start)),
                    "{lines:?}"
                );
            }
        }
        reply
    }

    fn cancel(&self) {
        // Nothing records here, so the recorder's part is left out.
        erase_previews(&self.runtime, &preview_sessions(&self.runtime), None);
    }

    fn parked(&self, pane: &str) -> usize {
        self.runtime.parked.lock().get(pane).map_or(0, Vec::len)
    }

    fn park(&self) {
        park_step(&self.runtime);
    }

    fn park_done(&self) {
        for _ in 0..20 {
            park_step(&self.runtime);
        }
    }
}

impl Timing {
    /// Short waits between two looks, and limits a busy machine still keeps:
    /// a refused call is retried long enough to outlast any refusal window,
    /// and a box hidden for a few reads returns within the wait.
    fn patient() -> Self {
        Self {
            grace: Duration::from_secs(1),
            update_max: Duration::from_secs(5),
            show_max: Duration::from_secs(5),
            marker_max: Duration::from_secs(5),
            check_max: Duration::from_secs(5),
            box_max: Duration::from_secs(5),
            ..Self::fast()
        }
    }

    /// For an update that finds an edited box, which it waits for in vain.
    fn hasty() -> Self {
        Self {
            update_max: Duration::from_millis(200),
            ..Self::patient()
        }
    }
}

const BEFORE: &str = "KEEP ME ";
const PREVIEW: &str = "so spawn agents and write the tests for the parser";
/// The preview a new hold types over a kept one in the random takes.
const HOLD_TEXT: &str = "please also fix the worklog entry";

/// The way a take reaches the preview in the box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// The hold's own final text.
    Final,
    /// `cancel` of the hold's own preview.
    CancelLive,
    /// `cancel` of a preview kept from a failed take.
    CancelKept,
    /// A `dictate` take over a kept preview.
    Dictate,
    /// A new hold over a kept preview, up to its final text.
    Hold,
    /// A take with no preview text in its pane: a hold with no preview at all.
    NoPreview,
}

impl Way {
    fn is_live(self) -> bool {
        matches!(self, Self::Final | Self::CancelLive)
    }
}

impl Rig {
    fn go(&self, way: Way) -> Option<Reply> {
        match way {
            Way::Final => return Some(self.finish()),
            Way::CancelLive => {
                erase_previews(&self.runtime, &preview_sessions(&self.runtime), Some(PANE));
            }
            Way::CancelKept => self.cancel(),
            Way::Dictate => return Some(self.dictate()),
            Way::Hold => {
                self.hold().show(HOLD_TEXT);
                return Some(self.finish());
            }
            Way::NoPreview => return Some(self.deliver()),
        }
        None
    }
}

/// What the box holds decides what is erased and whether the
/// final text goes in.
#[test]
fn what_the_box_shows_decides_what_is_erased() {
    use Way::{CancelKept, CancelLive, Dictate, Final, Hold};
    const TYPED: &str = "KEEP ME the final words ";
    type Edit = fn(&str) -> String;
    // With what stands in the box: whether a running take's preview goes,
    // whether a kept one does, and whether the text left needs a space ahead.
    let rows: [(&str, Edit, bool, bool, bool); 9] = [
        ("whole", |text| text.to_string(), true, true, true),
        (
            "a space behind",
            |text| format!("{text} "),
            true,
            true,
            true,
        ),
        (
            "a line break behind",
            |text| format!("{text}\n"),
            true,
            true,
            true,
        ),
        (
            "a space doubled",
            |text| text.replace("the tests", "the  tests"),
            true,
            true,
            true,
        ),
        (
            "a space gone",
            |text| text.replace("the tests", "thetests"),
            true,
            true,
            true,
        ),
        (
            "last word gone",
            |text| text.replace("parser", ""),
            true,
            false,
            false,
        ),
        (
            "typed behind",
            |text| format!("{text} in main.rs"),
            false,
            false,
            true,
        ),
        (
            "a word corrected",
            |text| text.replace("tests", "test"),
            false,
            false,
            true,
        ),
        (
            "a letter corrected",
            |text| text.replace("parser", "parsér"),
            false,
            false,
            true,
        ),
    ];
    let check = |height: usize, name: &str, edit: Edit, way: Way, goes: bool, space: bool| {
        let rig = Rig::new(BEFORE, 24, height);
        rig.hold().show(PREVIEW);
        if !way.is_live() {
            rig.fail();
        }
        rig.desk.edit(|screen| screen.text = edit(&screen.text));
        let left = rig.desk.text();
        let reply = rig.go(way);
        let expected = match (goes, way) {
            (true, CancelLive | CancelKept) => BEFORE.to_string(),
            (true, _) => TYPED.to_string(),
            (false, Dictate | Hold) => {
                format!("{left}{}the final words ", if space { " " } else { "" })
            }
            (false, _) => left,
        };
        let case = format!("{name}, {way:?}, {height} lines high: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{case}");
        let refused = matches!(reply, Some(Reply::Error(_)));
        assert_eq!(refused, !goes && way == Final, "{case}");
    };
    thread::scope(|scope| {
        for &(name, edit, live, kept, space) in &rows {
            scope.spawn(move || {
                for way in [Final, CancelLive, CancelKept, Dictate, Hold] {
                    let goes = if way.is_live() { live } else { kept };
                    check(20, name, edit, way, goes, space);
                    // Too low for all of it: nobody sees that only an end went.
                    check(2, name, edit, way, goes && name != "last word gone", space);
                }
            });
        }
    });
}

/// The person emptied the box: what they typed since stays, also when it reads
/// like the beginning of a kept preview or holds a short one inside a word.
#[test]
fn an_emptied_box_gets_the_final_text_behind_the_new_words() {
    for (preview, words, ways) in [
        (
            PREVIEW,
            "please check this ",
            &[Way::Final, Way::Dictate, Way::Hold][..],
        ),
        (PREVIEW, "so spawn ", &[Way::Dictate, Way::Hold]),
        ("to", "look into ", &[Way::Final, Way::Dictate]),
        ("edit", "", &[Way::Final]),
    ] {
        for &way in ways {
            let rig = Rig::new(BEFORE, 40, 20);
            rig.hold().show(preview);
            if !way.is_live() {
                rig.fail();
            }
            rig.desk.edit(|screen| screen.text = words.to_string());
            let reply = rig.go(way);
            let case = format!("{preview:?} gave way to {words:?}, {way:?}: {reply:?}");
            assert_eq!(rig.desk.text(), format!("{words}{FINAL} "), "{case}");
        }
    }
}

/// The person dictates into the middle of a sentence.
#[test]
fn a_preview_in_the_middle_of_a_text_leaves_both_sides_alone() {
    let long: String = (0..200).map(|at| format!("word{at} ")).collect();
    for way in [
        Way::Final,
        Way::CancelLive,
        Way::CancelKept,
        Way::Dictate,
        Way::Hold,
    ] {
        for final_text in [FINAL, long.trim()] {
            let mut rig = Rig::new("fix the bug", 40, 60);
            rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
                final_text.to_string()
            ))));
            rig.desk.press(&LEFT.repeat(3));
            let session = rig.hold();
            session.show("so spawn age");
            session.show(PREVIEW);
            assert_eq!(rig.desk.text(), format!("fix the {PREVIEW}bug"));
            if !way.is_live() {
                rig.fail();
            }
            let reply = match way {
                Way::Final if final_text != FINAL => Some(rig.deliver()),
                _ => rig.go(way),
            };
            let expected = match reply {
                Some(_) => format!("fix the {final_text} bug"),
                None => "fix the bug".to_string(),
            };
            assert_eq!(rig.desk.text(), expected, "{way:?}: {reply:?}");
            if way != Way::Final {
                break;
            }
        }
    }
}

/// A shell has no box: this take's own preview goes by its count, unless the
/// person changed it, and one kept from an earlier take is left alone.
#[test]
fn a_pane_without_a_box_loses_only_this_takes_preview() {
    let bar = "─".repeat(64);
    let shells = [
        "$ ls\nsrc  tests\n".to_string(),
        format!("$ cargo nextest run\n{bar}\n        PASS [ 0.004s] a::b\n{bar}\n     Summary\n"),
        format!("{bar}\n❯\u{a0}so spawn agents\n{bar}\n  ⏸ manual mode on\n\n"),
    ];
    for above in shells {
        for (way, expected) in [
            (Way::Final, "the final words ".to_string()),
            (Way::CancelLive, String::new()),
            (Way::CancelKept, PREVIEW.to_string()),
            (Way::Dictate, format!("{PREVIEW}the final words ")),
        ] {
            let mut screen = Screen::new("", 60, 20);
            screen.shell = Some(above.clone());
            let rig = Rig::with(screen, Timing::patient());
            let session = rig.hold();
            session.show("so spawn");
            session.show(PREVIEW);
            if !way.is_live() {
                rig.fail();
            }
            rig.go(way);
            assert_eq!(rig.desk.text(), expected, "{way:?} under {above}");
        }
    }
}

/// The person typed behind the preview, and then no box can be read any more:
/// an erase by count would take their words.
#[test]
fn a_changed_preview_is_not_counted_when_the_box_cannot_be_read() {
    for way in [Way::Final, Way::CancelLive] {
        let rig = Rig::with(Screen::new(BEFORE, 60, 20), Timing::hasty());
        let session = rig.hold();
        session.show(PREVIEW);
        rig.desk.press(" in main.rs");
        rig.desk.settle();
        // The next update still sees the box once.
        rig.desk.vanish_after(1);
        session.show(&format!("{PREVIEW} today"));
        let reply = rig.go(way);
        let left = format!("{BEFORE}{PREVIEW} in main.rs");
        assert_eq!(rig.desk.text(), left, "{way:?}: {reply:?}");
    }
}

/// The box does not show a space at its end, so the update that follows takes it
/// for a letter of the preview. The next answer then finds no tracked text and
/// stops the preview after the update limit, 5 seconds under this timing; the
/// final text still finds the preview behind that space.
#[test]
fn a_space_typed_while_the_preview_goes_on_leaves_with_it() {
    for typed in [" ", "   ", "\n"] {
        let rig = Rig::new(BEFORE, 60, 20);
        let session = rig.hold();
        session.show("so spawn agent");
        rig.desk.press(typed);
        rig.desk.settle();
        session.show("so spawn agents and");
        session.show(PREVIEW);
        let reply = rig.finish();
        assert_eq!(rig.desk.text(), "KEEP ME the final words ", "{reply:?}");
    }
}

/// herdr answers ok to every backspace and the box ignores them: the final text
/// goes nowhere, and `cancel` clears everything once they count again.
#[test]
fn a_box_that_ignores_the_backspaces_gets_no_final_text() {
    let ignoring = |keys: &str| match keys.contains(DEL) {
        true => Verdict::Ignore,
        false => Verdict::Take,
    };
    for (before, height) in [(BEFORE, 20), (BEFORE, 2), (" KEEP  ME", 2)] {
        for submit in [false, true] {
            let mut rig = Rig::new(before, 40, height);
            rig.runtime.delivery_settings.submit = submit;
            rig.runtime.preview_timing.check_max = Duration::from_millis(40);
            rig.hold().show(PREVIEW);
            rig.desk.policy(ignoring);
            let reply = rig.finish();
            assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
            assert_eq!(
                *held(&rig.desk.toasts),
                [
                    "Delivery failed: w1:p1: the live preview could not be erased; press cancel to \
                     clear it. The text is in the plugin log"
                ]
            );
            assert!(held(&rig.desk.submitted).is_empty());
            assert!(!rig.desk.text().contains(FINAL));
            rig.desk.policy(|_| Verdict::Take);
            rig.cancel();
            assert_eq!(rig.desk.text(), before, "submit={submit}");
        }
    }
}

/// The visible end of a phrase said over and over also shows when the person
/// deleted some of it, and an erase by count would reach into their text.
#[test]
fn a_scrolled_preview_that_repeats_itself_is_left_alone() {
    let rig = Rig::new(BEFORE, 40, 3);
    rig.hold().show(&"go on and ".repeat(40));
    rig.desk
        .edit(|screen| screen.text = screen.text.replacen("go on and ", "", 2));
    let left = rig.desk.text();
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), left);
}

/// The person deletes the preview, and their own text reads like it.
#[test]
fn a_text_ahead_that_reads_like_the_preview_stays() {
    let before = format!("{PREVIEW} ");
    for (deleted, expected) in [(false, true), (true, true)] {
        let rig = Rig::new(&before, 40, 20);
        rig.hold().show(PREVIEW);
        if deleted {
            rig.desk.edit(|screen| screen.text = before.clone());
        }
        let reply = rig.finish();
        assert_eq!(matches!(reply, Reply::Ok(_)), expected, "{reply:?}");
        assert_eq!(rig.desk.text(), format!("{before}{FINAL} "));
    }
}

/// The person types while the box still works off the backspaces, the preview's
/// own first letters included.
#[test]
fn words_typed_during_the_check_stay_and_nothing_hangs() {
    for (way, words) in [
        (Way::Final, "wait "),
        (Way::Final, "so "),
        (Way::CancelKept, "so "),
    ] {
        let rig = Rig::new(BEFORE, 40, 20);
        rig.hold().show(PREVIEW);
        if way == Way::CancelKept {
            rig.fail();
        }
        rig.desk.lag(|keys| match keys.matches(DEL).count() {
            0 | 1 => 0,
            _ => 150,
        });
        thread::scope(|scope| {
            scope.spawn(|| {
                wait_until_ready("the backspaces", || rig.desk.erases() > 0);
                // A person is slower than the next read of the box.
                thread::sleep(Duration::from_millis(50));
                rig.desk.press(words);
            });
            let began = std::time::Instant::now();
            rig.go(way);
            assert!(began.elapsed() < Duration::from_secs(4), "{way:?} hung");
        });
        rig.cancel();
        let end = if way == Way::Final {
            "the final words "
        } else {
            ""
        };
        assert_eq!(rig.desk.text(), format!("{BEFORE}{words}{end}"));
    }
}

/// The person goes back into the preview, changes a space and leaves the cursor
/// there: the marker lands in the middle, and comes off again.
#[test]
fn a_marker_in_the_middle_of_a_changed_preview_comes_off() {
    for way in [Way::Final, Way::CancelLive, Way::CancelKept] {
        for (keys, left) in [
            (
                " ",
                "KEEP ME so spawn agents and write the tests for  the parser",
            ),
            (
                "\u{7f}",
                "KEEP ME so spawn agents and write the tests forthe parser",
            ),
        ] {
            let rig = Rig::new(BEFORE, 40, 20);
            rig.hold().show(PREVIEW);
            if !way.is_live() {
                rig.fail();
            }
            rig.desk.press(&(LEFT.repeat("the parser".len()) + keys));
            rig.desk.settle();
            let reply = rig.go(way);
            assert_eq!(rig.desk.text(), left, "{way:?}: {reply:?}");
            assert_eq!(reply.is_some(), way == Way::Final);
            assert!(!matches!(reply, Some(Reply::Ok(_))), "{reply:?}");
        }
    }
}

/// The person types right behind the marker, before the box showed it alone: a
/// backspace would take their letters.
#[test]
fn words_typed_behind_the_marker_stay() {
    for way in [Way::Final, Way::CancelLive] {
        let rig = Rig::new(BEFORE, 60, 20);
        rig.hold().show(PREVIEW);
        rig.desk.settle();
        rig.desk.policy(|keys| match keys {
            "·" => Verdict::TakeWith("wait "),
            _ => Verdict::Take,
        });
        let reply = rig.go(way);
        let left = format!("{BEFORE}{PREVIEW}·wait ");
        assert_eq!(rig.desk.text(), left, "{way:?}: {reply:?}");
        assert!(!matches!(reply, Some(Reply::Ok(_))), "{reply:?}");
    }
}

/// The key goes down again while `cancel` still works in the pane: neither
/// holds the daemon up, and the new preview waits for its turn.
#[test]
fn a_new_hold_waits_for_the_cancel_at_work_in_its_pane() {
    let rig = Rig::new(BEFORE, 40, 20);
    rig.hold().show(PREVIEW);
    rig.fail();
    rig.desk.lag(|keys| match keys.matches(DEL).count() {
        0 | 1 => 0,
        _ => 80,
    });
    let recorder = silent_recorder();
    thread::scope(|scope| {
        scope.spawn(|| cancel(&recorder, &rig.runtime));
        wait_until_ready("the backspaces", || rig.desk.erases() > 0);
        drop(rig.runtime.hold.try_lock().expect("the hold guard is free"));
        drop(
            rig.runtime
                .preview_sessions
                .try_lock()
                .expect("the sessions are free"),
        );
        rig.hold().show("please also fix the parser");
    });
    assert_eq!(rig.desk.text(), "KEEP ME please also fix the parser");
    rig.finish();
    assert_eq!(rig.desk.text(), "KEEP ME the final words ");
}

/// A long final text goes in readable, whole and once, whatever herdr refuses.
/// A refusal kept up for good waits out the timing's one-second retry grace.
#[test]
fn a_long_final_text_is_typed_in_pieces_the_box_shows() {
    let long: String = (0..400).map(|at| format!("word{at} ")).collect();
    let refuse = |from: usize, count: usize| {
        let mut pieces = 0;
        move |keys: &str| {
            pieces += usize::from(keys.contains("word"));
            match keys.contains("word") && (from..from + count).contains(&pieces) {
                true => Verdict::Refuse,
                false => Verdict::Take,
            }
        }
    };
    for (name, from, count) in [
        ("none", 1, 0),
        ("the second, twice", 2, 2),
        ("for good", 3, 99_999),
    ] {
        let mut rig = Rig::new(BEFORE, 60, 8);
        rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(long.clone()))));
        rig.runtime.delivery_settings.stt_tags = true;
        rig.hold().show(PREVIEW);
        rig.desk.policy(refuse(from, count));
        let reply = rig.deliver();
        let text = rig.desk.text();
        let whole = format!("KEEP ME <stt>{}</stt> ", long.trim());
        if count < 99 {
            assert_eq!(text, whole, "{name}");
        } else {
            assert_eq!(text, whole[..BEFORE.len() + 512], "{name}");
            let Reply::Error(why) = reply else {
                panic!("a refused text is reported")
            };
            assert!(why.contains(long.trim()));
        }
    }
}

/// A small random number generator, so a seed names a case for good.
pub(super) struct Dice(pub(super) u64);

impl Dice {
    pub(super) fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 11) % 1_000_003).expect("a small number") % sides
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.roll(from.len())]
    }

    pub(super) fn words(&mut self, count: usize) -> String {
        const WORDS: [&str; 28] = [
            "so",
            "spawn",
            "agents",
            "and",
            "write",
            "the",
            "tests",
            "for",
            "a",
            "parser",
            "that",
            "we",
            "talked",
            "about",
            "I",
            "think",
            "it",
            "is",
            "ok.",
            "No,",
            "wait?",
            "e\u{301}te\u{301}",
            "кот",
            "👨\u{200d}👩\u{200d}👧",
            "漢漢漢",
            "https://example.com/a/b",
            "नमस्ते",
            "src/a/path/that/is/longer/than/half/a/line.rs",
        ];
        let words: Vec<&str> = (0..count).map(|_| self.pick(&WORDS)).collect();
        words.join(" ")
    }
}

/// What the person did to the box before the preview is erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edit {
    None,
    Space,
    Spaces,
    LineBreak,
    InnerSpaceGone,
    InnerSpaceDoubled,
    LastWords,
    AllOfIt,
    Typed,
    WordChanged,
    Replaced,
    /// Emptied, and words typed that the preview begins with.
    Begun,
    Emptied,
    CursorMoved,
    /// The person removes the space the preview was given ahead of it.
    SpaceGone,
    /// The person types a second space beside it.
    SpaceDoubled,
}

/// What herdr does while the preview is erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    None,
    Refuses { from: usize, count: usize },
    Ignores,
    TimesOut { at: usize, taken: bool },
}

/// What the box does around the person's edit and the end of the take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hide {
    None,
    /// Out of sight for the next read only, then back.
    OneRead,
    /// Out of sight while the person types, back during the wait for it.
    Returns,
    /// Out of sight until after the take has ended.
    End,
    AfterRead,
}

/// The columns a row of the simulated box takes.
fn box_columns(text: &str) -> usize {
    text.graphemes(true).map(box_wide).sum()
}

/// The columns one grapheme takes in the real box: two for `漢`, `中`, `😀`,
/// `✅` or a cluster joined by a zero-width joiner, one for a plain character,
/// and one per consonant of a Devanagari cluster.
fn box_wide(key: &str) -> usize {
    // Every consonant of a Hindi cluster takes a column.
    let consonants = key.matches(|c| ('\u{904}'..='\u{939}').contains(&c));
    let two = key.contains(['漢', '中', '😀', '\u{200d}', '✅']);
    consonants.count().max(1 + usize::from(two))
}

/// The front the simulated box shows when a marker is typed at the cursor
/// behind `front`, with `behind` behind it.
fn looked_front(front: &str, behind: &str, width: usize, height: usize, frameless: bool) -> String {
    let mut screen = Screen::new(front, width, height);
    screen.behind = behind.to_string();
    screen.frameless = frameless;
    screen.type_in("·");
    let rows = screen.rows();
    let hidden = rows.len().saturating_sub(height);
    let shown: Vec<String> = rows[hidden..]
        .iter()
        .map(|row| row.trim_end().to_string())
        .collect();
    let joined = shown.join("\n");
    let at = joined.find('·').expect("the marker shows in the box");
    joined[..at].to_string()
}

/// The space rule, by hand: whether a box showing `front` ahead of the cursor
/// needs one space before a dictation.
fn rule_space(front: &str, width: usize) -> bool {
    let Some(last) = front.chars().next_back() else {
        return false;
    };
    if last == '\n' {
        let above = &front[..front.len() - 1];
        let row = above.rsplit('\n').next().unwrap_or_default();
        let word = !row.is_empty() && !row.chars().any(char::is_whitespace);
        return word && box_columns(row) >= width;
    }
    if last.is_whitespace() {
        return false;
    }
    let opening = "([{“‘«‹„‚「『（［｛【〈《";
    if opening.contains(last) {
        return false;
    }
    if matches!(last, '"' | '\'' | '`') {
        let mut before = &front[..front.len() - last.len_utf8()];
        loop {
            let Some(prev) = before.chars().next_back() else {
                return false;
            };
            if prev.is_whitespace() || opening.contains(prev) {
                return false;
            }
            if matches!(prev, '"' | '\'' | '`') {
                before = &before[..before.len() - prev.len_utf8()];
                continue;
            }
            return true;
        }
    }
    true
}

/// The shape the box shows before an erase types its marker into it.
fn probed_front(screen: &Screen) -> Option<crate::delivery::input_box::InputBox> {
    let mut probe = screen.clone();
    let marker = "·•¤§¶†‡".chars().find(|c| !probe.whole().contains(*c))?;
    probe.type_in(marker.encode_utf8(&mut [0; 4]));
    let shown = crate::delivery::input_box::InputBox::find(&probe.draw())?;
    let (front, _) = shown.split(marker)?;
    Some(front)
}

/// Whether the erase of `preview` from this box drops an inner space at a row
/// break, as the base program does: it then leaves the preview's first letters
/// behind, a defect the change did not introduce.
fn base_drops_inner_space(screen: &Screen, preview: &str) -> bool {
    let Some(front) = probed_front(screen) else {
        return false;
    };
    let around = crate::delivery::input_box::Around::default();
    let preview = crate::delivery::input_box::composed(preview);
    let inner = |text: &str| text.trim().chars().filter(|c| c.is_whitespace()).count();
    [preview.clone(), format!(" {preview}")]
        .into_iter()
        .any(|candidate| {
            front.whole(&around, &candidate, "").is_some_and(|found| {
                crate::delivery::input_box::bare(&found)
                    == crate::delivery::input_box::bare(&candidate)
                    && inner(&found) < inner(&candidate)
            })
        })
}

/// Whether a scrolled box cannot find `preview` because the visible end repeats
/// earlier in it, so the base program leaves the preview alone.
fn base_scrolled_repeats(screen: &Screen, preview: &str) -> bool {
    let Some(front) = probed_front(screen) else {
        return false;
    };
    if !front.scrolled {
        return false;
    }
    let shown = crate::delivery::input_box::bare(front.text.trim_end());
    let wanted = crate::delivery::input_box::bare(preview);
    !shown.ends_with(&wanted)
        && wanted
            .find(&shown)
            .is_some_and(|at| at + shown.len() != wanted.len())
}

/// One random take from its first update to the last `cancel`. The error says
/// what the person would have lost or been left with.
fn random_take(seed: u64) -> Result<(), String> {
    use Edit::*;
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for _ in 0..5 {
        dice.roll(2);
    }
    // Before: the text on both sides of the cursor, some of it still arriving.
    let count = dice.pick(&[0, 2, 8, 60]);
    let mut ahead = dice.words(count).replace("e\u{301}", "é");
    if ahead.is_empty() && dice.roll(2) == 0 {
        ahead = dice
            .pick(&["\"", "'", "`", "(", "[", "{", "“", "‘", "«", "（"])
            .to_string();
    } else if !ahead.is_empty() {
        ahead.push_str(dice.pick(&[
            "",
            " ",
            " ",
            "  ",
            "\n",
            "(",
            "[",
            "{",
            "“",
            "‘",
            "«",
            "‹",
            "„",
            "‚",
            "「",
            "『",
            "（",
            "［",
            "｛",
            "【",
            "〈",
            "《",
            " \"",
            " '",
            " `",
            " (\"",
            "\"NOTE\"",
            "(a)",
            "don'",
            "[Image #1]",
            "/goal",
        ]));
    }
    let count = dice.pick(&[0, 0, 1, 12]);
    let behind = dice.pick(&["", " "]).to_string() + &dice.words(count).replace("e\u{301}", "é");
    let behind = if count == 0 { String::new() } else { behind };
    let way = dice.pick(&[
        Way::Final,
        Way::Final,
        Way::CancelLive,
        Way::CancelKept,
        Way::Dictate,
        Way::Hold,
        Way::NoPreview,
    ]);
    let edit = dice.pick(&[
        None,
        None,
        Space,
        Spaces,
        LineBreak,
        InnerSpaceGone,
        InnerSpaceDoubled,
        LastWords,
        AllOfIt,
        Typed,
        WordChanged,
        Replaced,
        Begun,
        Emptied,
        CursorMoved,
        SpaceGone,
        SpaceDoubled,
    ]);
    let full_word = dice.roll(if matches!(edit, SpaceGone | SpaceDoubled) {
        1
    } else {
        6
    }) == 0;
    let width = if full_word {
        dice.pick(&[12, 24, 30, 50, 60])
    } else if matches!(edit, SpaceGone | SpaceDoubled) {
        dice.pick(&[24, 30, 50, 60, 5000, 50_000])
    } else {
        dice.pick(&[50, 60, 100, 5000])
    };
    // A front of one single word that fills a line to its last column, or has
    // a line break behind it.
    let ahead = if full_word {
        let word = "a".repeat(width);
        if dice.roll(2) == 0 {
            format!("{word}\n")
        } else {
            word
        }
    } else {
        ahead
    };
    // A box that cuts off lines below the cursor is another matter.
    let height = if behind.is_empty() {
        dice.pick(&[2, 3, 4, 8, 30])
    } else {
        600
    };
    let arriving = dice.roll(4) == 0 && ahead.chars().count() > 12;
    let cut = if arriving {
        ahead.char_indices().nth_back(9).map_or(0, |(at, _)| at)
    } else {
        ahead.len()
    };
    let frameless = dice.roll(4) == 0;
    let mut screen = Screen::new(&ahead[..cut], width, height);
    screen.behind.clone_from(&behind);
    screen.frameless = frameless;
    let begin_space = rule_space(
        &looked_front(&ahead, &behind, width, height, frameless),
        width,
    );
    let edit = match edit {
        SpaceGone | SpaceDoubled if !begin_space => None,
        edit => edit,
    };
    if way == Way::NoPreview {
        let edit = match edit {
            InnerSpaceGone | InnerSpaceDoubled | LastWords | WordChanged | Begun | SpaceGone
            | SpaceDoubled => Typed,
            edit => edit,
        };
        let case = format!(
            "seed {seed}: {width}x{height}, {edit:?}, no preview, {} ahead, {} behind",
            ahead.graphemes(true).count(),
            behind.graphemes(true).count(),
        );
        let rig = Rig::with(screen, Timing::patient()).claude();
        if arriving {
            rig.desk.press(&ahead[cut..]);
        }
        rig.desk.edit(|screen| {
            let text = &mut screen.text;
            match edit {
                None | CursorMoved => {}
                Space => text.push(' '),
                Spaces => text.push_str("   "),
                LineBreak => text.push('\n'),
                Typed => text.push_str(" in main.rs"),
                AllOfIt => text.clone_from(&ahead),
                Replaced => *text = "please check this ".to_string(),
                Emptied => text.clear(),
                _ => unreachable!("a front edit"),
            }
            if matches!(edit, Replaced | Emptied) {
                screen.behind.clear();
            }
        });
        if edit == CursorMoved {
            rig.desk.press(&LEFT.repeat(1 + dice.roll(9)));
        }
        rig.desk.settle();
        // A box that cuts off the cursor's own line shows no marker.
        if edit == CursorMoved && probed_front(&held(&rig.desk.root)).is_none() {
            return Ok(());
        }
        let (front, behind) = {
            let screen = held(&rig.desk.root);
            (screen.text.clone(), screen.behind.clone())
        };
        let reply = rig.deliver();
        let after = rig.desk.text();
        if !matches!(reply, Reply::Ok(_)) {
            return Err(format!("{case}: rejected: {reply:?}"));
        }
        let space = rule_space(
            &looked_front(&front, &behind, width, height, frameless),
            width,
        );
        let expected = format!("{front}{}{FINAL} {behind}", if space { " " } else { "" });
        if after != expected {
            return Err(format!("{case}: box {after:?}, wanted {expected:?}"));
        }
        if journalled(&rig.journal)
            .iter()
            .any(|line| line.starts_with("typing without a look"))
        {
            return Err(format!(
                "{case}: the look failed: {:?}",
                journalled(&rig.journal)
            ));
        }
        return Ok(());
    }
    // An update after the edit goes on only when the preview still stands there.
    let late_update = dice.roll(3) == 0;
    let trouble = match dice.roll(5) {
        0 => Trouble::Refuses {
            from: 1 + dice.roll(5),
            count: 4,
        },
        1 => Trouble::Refuses {
            from: 1 + dice.roll(5),
            count: 99_999,
        },
        2 => Trouble::Ignores,
        3 => Trouble::TimesOut {
            at: 1 + dice.roll(5),
            taken: dice.roll(2) == 0,
        },
        _ => Trouble::None,
    };
    // Leaves out a box that ignores backspaces: the spec's accepted residuals
    // say an input box that ignores backspaces keeps the marker.
    if trouble == Trouble::Ignores {
        return Ok(());
    }
    let hide = if way.is_live() {
        let mut hide = dice.pick(&[
            Hide::None,
            Hide::None,
            Hide::None,
            Hide::OneRead,
            Hide::Returns,
            Hide::End,
            Hide::AfterRead,
        ]);
        if hide == Hide::AfterRead && way != Way::Final {
            hide = Hide::None;
        }
        hide
    } else {
        Hide::None
    };
    let field_closes = edit == Edit::None && !arriving && !late_update;
    let field_closes =
        field_closes && hide == Hide::None && trouble == Trouble::None && dice.roll(4) == 0;
    let returns_for = 1 + dice.roll(2);
    let space_only = matches!(
        edit,
        Space | Spaces | LineBreak | InnerSpaceGone | InnerSpaceDoubled
    );
    let mut rig = Rig::with(
        screen,
        if late_update && !space_only {
            Timing::hasty()
        } else {
            Timing::patient()
        },
    )
    .claude();
    if field_closes {
        rig.desk.hide_field_for(1_000_000);
    }
    if trouble == Trouble::Ignores {
        // This box never empties, and nobody has to wait for it.
        rig.runtime.preview_timing.check_max = Duration::from_millis(300);
    }
    // A busy test machine must not cut a wait short that the box outlasts:
    // the patient timing's box_max is long enough for a box hidden for a few
    // reads to return under load.
    let lags = [
        dice.roll(3) as u64,
        dice.roll(3) as u64,
        dice.roll(12) as u64,
    ];
    let mut call = 0;
    rig.desk.lag(move |_| {
        call += 1;
        lags[call % 3]
    });

    let count = 1 + dice.pick(&[0, 2, 8, 30]);
    let mut preview = dice.words(count);
    let session = rig.hold();
    if arriving {
        rig.desk.press(&ahead[cut..]);
    }
    session.show(&preview);
    for _ in 0..dice.roll(4) {
        if dice.roll(3) == 0 {
            let all = preview.graphemes(true).count();
            let kept = all - dice.roll(all);
            preview = preview.graphemes(true).take(kept).collect();
        }
        let more = match dice.roll(3) {
            0 => 1,
            1 => 1 + dice.roll(3),
            _ => 1 + dice.roll(40),
        };
        preview = format!("{} {}", preview.trim_end(), dice.words(more))
            .trim()
            .to_string();
        rig.desk.settle();
        session.show(&preview);
        // A scrolled box whose preview hears an empty answer keeps its one
        // space: the answer touches neither the box nor herdr.
        rig.desk.settle();
        if dice.roll(4) == 0 && !held(&rig.desk.root).draw().contains("my-session") {
            let stood = rig.desk.text();
            let calls = held(&rig.desk.calls).len();
            let reads = rig.desk.reads();
            session.show("");
            if rig.desk.text() != stood
                || held(&rig.desk.calls).len() != calls
                || rig.desk.reads() != reads
            {
                return Err(format!(
                    "seed {seed}: an empty answer touched the box or herdr"
                ));
            }
            rig.desk.settle();
            let back = 1 + dice.roll(4);
            preview = dice.words(back);
            session.show(&preview);
        }
    }
    // One call of one more update may fail before the person edits anything.
    let tripped = dice.roll(4) == 0;
    if tripped {
        let at = 1 + dice.roll(2);
        let verdict = dice.pick(&[Verdict::Refuse, Verdict::TimeOutTaken, Verdict::TimeOutLost]);
        let mut calls = 0;
        rig.desk.policy(move |_| {
            calls += 1;
            if calls == at {
                verdict
            } else {
                Verdict::Take
            }
        });
        let kept = preview.graphemes(true).count().saturating_sub(5);
        preview = preview.graphemes(true).take(kept).collect::<String>() + " tripped here";
        rig.desk.settle();
        session.show(&preview);
        rig.desk.policy(|_| Verdict::Take);
    }
    // Behind a failed update stands what it left: only whole edits make sense.
    rig.desk.settle();
    // A space scrolled out of sight counts as typed, so an edit of it cannot
    // be told once the box scrolls past it.
    let tight = {
        let screen = held(&rig.desk.root);
        screen.rows().len() >= screen.height
    };
    let edit = match edit {
        InnerSpaceGone | InnerSpaceDoubled | LastWords | WordChanged
            if tripped || !preview.contains(' ') =>
        {
            Typed
        }
        SpaceGone | SpaceDoubled if tripped || late_update || tight => None,
        edit => edit,
    };
    let case = format!(
        "seed {seed}: {width}x{height}, {edit:?}, late update {late_update}, tripped {tripped}, \
         {trouble:?}, {hide:?}, {way:?}, {begin_space} space, {} ahead, {} behind, {} of preview",
        ahead.graphemes(true).count(),
        behind.graphemes(true).count(),
        preview.graphemes(true).count()
    );
    let composed = |text: &str| text.replace("e\u{301}", "é");
    let shown = if begin_space {
        format!(" {}", composed(&preview))
    } else {
        composed(&preview)
    };
    if !tripped && !field_closes && rig.desk.text() != format!("{ahead}{shown}{behind}") {
        return Err(format!("{case}: the updates left {:?}", rig.desk.text()));
    }
    let begun = match (way.is_live(), preview.rfind(' ')) {
        // A running take's preview may be taken for shortened from half of it on.
        _ if tripped || preview.graphemes(true).count() < 5 => String::new(),
        (true, _) | (_, Option::None) => preview.graphemes(true).take(1).collect(),
        (_, Some(at)) => preview[..at].to_string(),
    };
    if field_closes {
        rig.desk.show_box();
    }
    match hide {
        Hide::None => {}
        Hide::OneRead => rig.desk.hide_for(1),
        Hide::Returns => rig.desk.hide_for(1 + returns_for),
        Hide::End => rig.desk.hide_for(1_000_000),
        Hide::AfterRead => rig.desk.hide_after(1),
    }
    rig.desk.edit(|screen| {
        let text = &mut screen.text;
        // Words changed out of sight are not the plugin's to notice, so an edit
        // inside the preview is at its last space, which always shows.
        let inner = text[ahead.len()..].rfind(' ').map(|at| ahead.len() + at);
        match (edit, inner) {
            (None, _) => {}
            (Space, _) => text.push(' '),
            (Spaces, _) => text.push_str("   "),
            (LineBreak, _) => text.push('\n'),
            (AllOfIt, _) => text.clone_from(&ahead),
            (Replaced, _) => *text = "please check this ".to_string(),
            (Begun, _) => *text = composed(&begun),
            (Emptied, _) => text.clear(),
            (CursorMoved, _) => {}
            (InnerSpaceGone, Some(at)) => drop(text.remove(at)),
            (InnerSpaceDoubled, Some(at)) => text.insert(at, ' '),
            (LastWords, Some(at)) => *text = text[..=at].to_string(),
            (WordChanged, Some(at)) => text.insert_str(at, "ly"),
            (SpaceGone, _) => {
                if text.as_bytes().get(ahead.len()) == Some(&b' ') {
                    text.remove(ahead.len());
                }
            }
            (SpaceDoubled, _) => {
                if text.as_bytes().get(ahead.len()) == Some(&b' ') {
                    text.insert(ahead.len(), ' ');
                }
            }
            (_, Option::None) | (Typed, _) => text.push_str(" in main.rs"),
        }
        if matches!(edit, Replaced | Begun | Emptied) {
            screen.behind.clear();
        }
    });
    if edit == CursorMoved {
        let left = LEFT.repeat(1 + dice.roll(9));
        rig.desk.edit(|screen| screen.type_in(&left));
    }
    // A word changed out of sight is not the plugin's to notice.
    let shown = crate::delivery::input_box::bare(&held(&rig.desk.root).draw());
    let changed = preview.rfind(' ').map_or("", |at| &preview[at + 1..]);
    let changed = format!("ly{}", crate::delivery::input_box::bare(changed));
    if edit == WordChanged && !shown.contains(&changed) {
        return Ok(());
    }
    let mut latest = preview.clone();
    let before_late = rig.desk.text();
    let late_calls = held(&rig.desk.calls).len();
    if late_update {
        rig.desk.settle();
        let grown = if dice.roll(2) == 0 { "" } else { "ing" };
        latest = format!("{preview}{grown} {}", dice.words(3));
        session.show(&latest);
    }
    if late_update
        && hide != Hide::None
        && (rig.desk.text() != before_late || held(&rig.desk.calls).len() != late_calls)
    {
        return Err(format!(
            "seed {seed}: {hide:?}: an update changed the hidden box: {:?}",
            rig.desk.text()
        ));
    }
    let edited = rig.desk.text();
    // A box that cuts off the cursor's own line shows no marker.
    if edit == CursorMoved && probed_front(&held(&rig.desk.root)).is_none() {
        return Ok(());
    }
    let (cursor_text, cursor_behind) = {
        let screen = held(&rig.desk.root);
        (screen.text.clone(), screen.behind.clone())
    };
    let scrolled = height < 60 && !held(&rig.desk.root).draw().contains("my-session");
    let behind = if matches!(edit, Replaced | Begun | Emptied) {
        String::new()
    } else {
        behind
    };
    // What the box has to look like once the preview is gone, or `None` when it
    // was the person's to change and has to stay.
    let own = match edit {
        LastWords | AllOfIt if scrolled => Option::None,
        None | Space | Spaces | LineBreak | InnerSpaceGone | InnerSpaceDoubled | SpaceGone
        | SpaceDoubled | AllOfIt => Some(ahead.clone()),
        LastWords if way.is_live() => {
            // Less than this is no beginning of the preview any more.
            let whole = composed(&preview);
            let left = whole.rsplit_once(' ').map_or(0, |(left, _)| bare_len(left));
            let enough = left >= bare_len(&whole).div_ceil(2).min(24);
            let front = edited.strip_suffix(&behind).unwrap_or(&edited);
            Some(if enough {
                ahead.clone()
            } else {
                front.to_string()
            })
        }
        LastWords => Option::None,
        Replaced | Begun | Emptied if scrolled => Option::None,
        Replaced => Some("please check this ".to_string()),
        Begun => Some(composed(&begun)),
        Emptied => Some(String::new()),
        Typed | WordChanged | CursorMoved => Option::None,
    };
    let final_space = match &own {
        Some(own) => {
            let front = if edit == SpaceDoubled {
                format!("{own} ")
            } else {
                own.clone()
            };
            rule_space(
                &looked_front(&front, &cursor_behind, width, height, frameless),
                width,
            )
        }
        Option::None => rule_space(
            &looked_front(&cursor_text, &cursor_behind, width, height, frameless),
            width,
        ),
    };
    // An inner space that hides at a row break, or a scrolled box whose visible
    // end repeats, can leave some of the preview. The person's text and the
    // markers are checked all the same.
    let base_defect = {
        let screen = held(&rig.desk.root).clone();
        let old =
            base_drops_inner_space(&screen, &latest) || base_scrolled_repeats(&screen, &latest);
        let new = way == Way::Hold && {
            let mut probe = screen;
            probe.type_in(HOLD_TEXT);
            base_drops_inner_space(&probe, HOLD_TEXT) || base_scrolled_repeats(&probe, HOLD_TEXT)
        };
        old || new
    };
    if !way.is_live() {
        rig.fail();
    }

    // The erase, with a herdr in trouble and a person who types a word.
    let mut calls = 0;
    let desk = Arc::clone(&rig.desk);
    rig.desk.policy(move |keys| {
        if desk.hidden() {
            return Verdict::Take;
        }
        calls += 1;
        match trouble {
            Trouble::Refuses { from, count } if (from..from + count).contains(&calls) => {
                Verdict::Refuse
            }
            Trouble::Ignores if keys.contains(DEL) => Verdict::Ignore,
            Trouble::TimesOut { at, taken } if at == calls => {
                if taken {
                    Verdict::TimeOutTaken
                } else {
                    Verdict::TimeOutLost
                }
            }
            _ => Verdict::Take,
        }
    });
    let typing = dice.roll(3) == 0 && edit != CursorMoved && hide == Hide::None;
    let first: String = latest.graphemes(true).take(2).collect();
    let word = if dice.roll(2) == 0 {
        "QX1 ".to_string()
    } else {
        composed(&first) + " "
    };
    if typing {
        rig.desk.person_after(1 + dice.roll(6), &word);
    }
    let calls_before_go = held(&rig.desk.calls).len();
    let reply = rig.go(way);
    let mut after = rig.desk.text();
    let mut calls = held(&rig.desk.calls).clone();
    *held(&rig.desk.word) = Option::None;
    let mut released_failure = false;
    let mut hidden_at_end = matches!(hide, Hide::End | Hide::AfterRead);
    if hidden_at_end && way == Way::Final && rig.parked(PANE) == 0 {
        return Err(format!("{case}: a hidden take did not park: {reply:?}"));
    }
    if rig.parked(PANE) > 0 {
        if rig.desk.text() != edited {
            return Err(format!(
                "{case}: a parked box changed: {:?}",
                rig.desk.text()
            ));
        }
        if calls[calls_before_go..]
            .iter()
            .any(|call| call != "•" && call != &DEL.to_string())
        {
            return Err(format!("{case}: a parked take sent {calls:?}"));
        }
        if !matches!(reply, Some(Reply::Ok(_))) {
            return Err(format!("{case}: a parked take answered {reply:?}"));
        }
        let lines = journalled(&rig.journal).len();
        rig.desk.show_box();
        for _ in 0..50 {
            if rig.parked(PANE) == 0 {
                break;
            }
            park_step(&rig.runtime);
            std::thread::sleep(Duration::from_millis(1));
        }
        if rig.parked(PANE) != 0 {
            return Err(format!("{case}: the parked take never went in"));
        }
        released_failure = journalled(&rig.journal)[lines..]
            .iter()
            .any(|line| line.starts_with("delivery failed:"));
        after = rig.desk.text();
        calls = held(&rig.desk.calls).clone();
        hidden_at_end = released_failure;
    } else if hidden_at_end {
        if after != edited {
            return Err(format!("{case}: a hidden box changed: {after:?}"));
        }
        if calls.len() != calls_before_go {
            return Err(format!("{case}: sent while hidden: {calls:?}"));
        }
    }
    let end = |text: &str| -> String {
        let from = text.char_indices().rev().nth(70).map_or(0, |(at, _)| at);
        text[from..].to_string()
    };
    let fail = |what: &str, text: &str| {
        let calls: Vec<String> = calls
            .iter()
            .rev()
            .take(9)
            .rev()
            .map(|keys| match keys.matches(DEL).count() {
                0 => end(keys),
                count => format!("DEL {count} {}", end(keys).replace(DEL, "")),
            })
            .collect();
        Err(format!(
            "{case}: {what}: {:?}, after the edit {:?}, own {own:?}, {reply:?}, {calls:?}",
            end(text),
            end(&edited)
        ))
    };
    // A word typed in the moment between a look and its backspaces may lose
    // letters to them. Every other one stays.
    let typed_at = calls.iter().position(|keys| keys.starts_with(PERSON));
    let unlucky = typed_at.is_some_and(|at| calls[at + 1..].iter().any(|keys| keys.contains(DEL)));
    let marked = |text: &str| text.contains(['·', '•', '¤', '§', '¶', '†', '‡']);
    let cleared = matches!(edit, Replaced | Begun | Emptied);
    let around = |text: &str| {
        let front = match &own {
            Some(own) => own.clone(),
            // The cursor went back over at most this much.
            Option::None if edit == CursorMoved => {
                let kept = ahead.graphemes(true).count().saturating_sub(10);
                ahead.graphemes(true).take(kept).collect()
            }
            // What a failed update left can be the preview's.
            Option::None if tripped && !cleared => ahead.clone(),
            Option::None => edited.strip_suffix(&behind).unwrap_or(&edited).to_string(),
        };
        text.starts_with(front.trim_end()) && text.ends_with(behind.trim_start())
    };
    if !around(&after) {
        return fail("ate", &after);
    }
    if typed_at.is_some() && !unlucky && !after.contains(word.trim()) {
        return fail("ate the word", &after);
    }
    if typed_at.is_some() {
        // The rest is about a person who watches.
        return Ok(());
    }
    // A space that a wrap or a line break hides leaves a letter or two.
    let clean = |text: &str, middle: &str| {
        let Some(own) = &own else { return false };
        if base_defect {
            return true;
        }
        let middle_of = text
            .strip_prefix(own.as_str())
            .and_then(|rest| rest.strip_suffix(behind.as_str()))
            .and_then(|rest| rest.strip_suffix(middle));
        let latest = composed(&latest);
        middle_of.is_some_and(|left| {
            // Three typed spaces, and one at each line that may end in a cut
            // word: two of the long paths do not fit into a narrow line. The
            // wide box has none, but one space the person doubled is theirs.
            let mut hidden = match (width, edit) {
                (5000, LineBreak) => 3,
                (50_000 | 5000, _) => 0,
                _ => 6,
            };
            if edit == SpaceDoubled {
                hidden = hidden.max(1);
            }
            // Without the preview, whitespace typed for it is the person's own.
            // Hidden spaces ahead of the preview can leave them and the
            // preview's first letters behind.
            let trimmed = left.trim_end();
            let kept = trimmed.trim_start();
            (left.graphemes(true).count() <= hidden && latest.trim_start().starts_with(kept))
                || (tripped && left.trim().is_empty())
        })
    };
    if !released_failure {
        if let Some(Reply::Ok(_)) = reply {
            if marked(&after) {
                return fail("a marker stayed", &after);
            }
            let middle = format!("{}{FINAL} ", if final_space { " " } else { "" });
            if own.is_some() && !clean(&after, &middle) {
                return fail("typed in the wrong place", &after);
            }
            if own.is_none() && edit != CursorMoved && !tripped && !late_update && !base_defect {
                let expected = format!(
                    "{cursor_text}{}{FINAL} {cursor_behind}",
                    if final_space { " " } else { "" }
                );
                if after != expected {
                    return fail("typed without the space the front asks for", &after);
                }
            }
            // After a failed or a late update a moved cursor can stand right behind
            // the whole of what the box got.
            let sure = edit != CursorMoved || !(tripped || late_update);
            if own.is_none() && way == Way::Final && sure && bare_len(&preview) >= 60 {
                return fail("typed behind a changed preview", &after);
            }
            return Ok(());
        }
    }
    if trouble == Trouble::None && reply.is_some() && !hidden_at_end && !released_failure {
        // What a failed update left out of sight cannot be told either, and of a
        // letter or two it left, one kept back by a hidden space is the whole.
        if own.is_some() && !(tripped && (scrolled || space_only)) && !base_defect {
            return fail("refused for nothing", &after);
        }
        if own.is_none() && after != edited {
            return fail("touched a changed preview", &after);
        }
    }
    rig.desk.policy(|_| Verdict::Take);
    rig.desk.show_box();
    rig.cancel();
    let cancelled = rig.desk.text();
    if marked(&cancelled) {
        return fail("a marker stayed", &cancelled);
    }
    if !around(&cancelled) {
        return fail("cancel ate", &cancelled);
    }
    // Once its take is over, a shortened preview is the person's text.
    let kept = edit == LastWords && (trouble != Trouble::None || hidden_at_end);
    if own.is_some() && !kept && !cancelled.contains(FINAL) && !clean(&cancelled, "") {
        return fail("cancel left some of the preview", &cancelled);
    }
    Ok(())
}

fn bare_len(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// Random edits, sizes, lags and herdr failures, a cursor anywhere and a person
/// who types at any moment: the person's text is never touched, a final text
/// stands only behind it, a refused one is reachable (`Rig::take`), and a
/// `cancel` leaves no marker.
///
/// A few seconds long, because each take waits for a box that works off its keys
/// on a thread of its own. `FUZZ_CASES` and `FUZZ_FROM` run other takes.
///
/// What the takes leave out, because the box cannot show it: words changed where
/// a scrolled box hides them, a running take's preview typed again from its
/// beginning, and an edited box that herdr cannot read.
#[test]
fn no_random_take_eats_the_persons_text() {
    let number = |name: &str, default: u64| {
        let given = std::env::var(name).ok();
        given.map_or(default, |value| value.parse().expect("a number"))
    };
    let (first, count) = (number("FUZZ_FROM", 1), number("FUZZ_CASES", 100));
    let next = std::sync::atomic::AtomicU64::new(first);
    let failed = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::SeqCst);
                if seed >= first + count {
                    return;
                }
                // A panic in one take is named by its seed and does not hide
                // the other takes' failures.
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| random_take(seed))) {
                    Ok(Ok(())) => {}
                    Ok(Err(why)) => held(&failed).push(why),
                    Err(payload) => {
                        let why = payload
                            .downcast_ref::<&str>()
                            .map(|text| (*text).to_string())
                            .or_else(|| payload.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panicked".to_string());
                        held(&failed).push(format!("seed {seed}: {why}"));
                    }
                }
            });
        }
    });
    let failed = held(&failed);
    println!("{count} random takes, {} failed", failed.len());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The text a take recognises.
fn say(rig: &mut Rig, text: &str) {
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
        text.to_string()
    ))));
}

/// The journal lines that say the look ahead failed.
fn look_lines(rig: &Rig) -> Vec<String> {
    journalled(&rig.journal)
        .into_iter()
        .filter(|line| line.starts_with("typing without a look at the input box ahead:"))
        .collect()
}

/// Run one take behind `before`, with a preview (`Some`) or without one, and
/// return the box once its final text is in.
fn box_after_take(before: &str, preview: bool, text: &str) -> String {
    let mut rig = Rig::new(before, 60, 20);
    say(&mut rig, text);
    if preview {
        let session = rig.hold();
        session.show(text);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
    } else {
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
    }
    rig.desk.text()
}

/// A hold's preview gets one space ahead, and the final text over it keeps
/// exactly that one.
#[test]
fn a_hold_preview_gets_one_space_and_its_final_text_keeps_it() {
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix");
    assert_eq!(rig.desk.text(), "NOTE fix");
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it ");
}

/// A take without a preview gets one space ahead too.
#[test]
fn a_take_without_a_preview_gets_one_space() {
    let mut rig = Rig::new("NOTE", 60, 20);
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it ");
}

/// An empty box, a front ending in whitespace and one ending in a line break
/// get no space, and two takes in a row keep exactly one space between them.
#[test]
fn an_empty_or_whitespace_front_gets_no_space_and_two_takes_stay_apart() {
    for (before, expected) in [
        ("", "fix it "),
        ("NOTE ", "NOTE fix it "),
        ("NOTE\n", "NOTE\nfix it "),
    ] {
        for preview in [false, true] {
            assert_eq!(
                box_after_take(before, preview, "fix it"),
                expected,
                "{before:?}, preview={preview}"
            );
        }
    }
    for preview in [false, true] {
        let mut rig = Rig::new("", 60, 20);
        say(&mut rig, "one");
        if preview {
            let session = rig.hold();
            session.show("one");
            rig.finish();
        } else {
            rig.dictate();
        }
        assert_eq!(rig.desk.text(), "one ", "preview={preview}");
        say(&mut rig, "two");
        if preview {
            let session = rig.hold();
            session.show("two");
            rig.finish();
        } else {
            rig.dictate();
        }
        assert_eq!(rig.desk.text(), "one two ", "preview={preview}");
    }
}

/// The rule's table of opening brackets and quotes, and the straight ones in
/// every position that counts as opening or closing.
#[test]
fn the_rule_table_decides_who_gets_the_space() {
    let check = |before: &str, expected: &str| {
        for preview in [false, true] {
            assert_eq!(
                box_after_take(before, preview, "fix it"),
                expected,
                "{before:?}, preview={preview}"
            );
        }
    };
    let opening = [
        '(', '[', '{', '“', '‘', '«', '‹', '„', '‚', '「', '『', '（', '［', '｛', '【', '〈', '《',
    ];
    for ch in opening {
        check(&format!("NOTE {ch}"), &format!("NOTE {ch}fix it "));
    }
    for ch in ['"', '\'', '`'] {
        check(&ch.to_string(), &format!("{ch}fix it "));
        check(&format!("say {ch}"), &format!("say {ch}fix it "));
        check(&format!("({ch}"), &format!("({ch}fix it "));
        check(&format!("{ch}{ch}"), &format!("{ch}{ch}fix it "));
    }
    for before in [
        "NOTE (", "say \"", "say '", "say `", "\"", "(\"", "\"\"", "“",
    ] {
        check(before, &format!("{before}fix it "));
    }
    for before in ["\"NOTE\"", "(a)", "don'", "[Image #1]", "/goal"] {
        check(before, &format!("{before} fix it "));
    }
}

/// `cancel` takes the preview's space with the preview, live or kept.
#[test]
fn cancel_leaves_the_front_without_a_space() {
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "NOTE");

    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.fail();
    rig.cancel();
    assert_eq!(rig.desk.text(), "NOTE");
}

/// A preview that grows, shrinks, changes its first word and survives an
/// empty answer keeps exactly one space ahead of it.
#[test]
fn a_preview_keeps_one_space_as_it_changes() {
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    for shown in ["fix", "fix it", "fix", "six it", "six", "", "more text"] {
        session.show(shown);
        let expected = if shown.is_empty() {
            "NOTE six".to_string()
        } else {
            format!("NOTE {shown}")
        };
        assert_eq!(rig.desk.text(), expected, "{shown:?}");
    }
    say(&mut rig, "more text");
    rig.finish();
    assert_eq!(rig.desk.text(), "NOTE more text ");
}

/// The person takes the preview's space out, replaces it with a full stop, or
/// doubles it; the erase counts what the box shows.
#[test]
fn the_person_takes_the_preview_space_out_or_doubles_it() {
    fn space_gone(screen: &mut Screen) {
        screen.text.remove("NOTE".len());
    }
    fn space_dot(screen: &mut Screen) {
        screen
            .text
            .replace_range("NOTE".len().."NOTE".len() + 1, ".");
    }
    fn space_doubled(screen: &mut Screen) {
        screen.text.insert("NOTE".len(), ' ');
    }
    for (name, edit, cancel_ok, final_text) in [
        (
            "gone",
            space_gone as fn(&mut Screen),
            "NOTE".to_string(),
            "NOTE fix it ",
        ),
        ("dot", space_dot, "NOTE.".to_string(), "NOTE. fix it "),
        ("doubled", space_doubled, "NOTE".to_string(), "NOTE fix it "),
    ] {
        // The live take's final text.
        let mut rig = Rig::new("NOTE", 60, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(edit);
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{name} final: {reply:?}");
        assert_eq!(rig.desk.text(), final_text, "{name} final");
        // `cancel` of the live preview.
        let rig = Rig::new("NOTE", 60, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(edit);
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        let left = rig.desk.text();
        if name == "doubled" {
            assert!(
                left == cancel_ok || left == format!("{cancel_ok} "),
                "{name}: {left:?}"
            );
        } else {
            assert_eq!(left, cancel_ok, "{name} live cancel");
        }
        // `cancel` of a kept preview.
        let rig = Rig::new("NOTE", 60, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.fail();
        rig.desk.edit(edit);
        rig.cancel();
        let left = rig.desk.text();
        if name == "doubled" {
            assert!(
                left == cancel_ok || left == format!("{cancel_ok} "),
                "{name}: {left:?}"
            );
        } else {
            assert_eq!(left, cancel_ok, "{name} kept cancel");
        }
    }
}

/// The front the person makes during the take decides, not the one the preview
/// began behind.
#[test]
fn the_front_the_person_makes_decides_the_space() {
    for (before, shown, edited, expected) in [
        ("NOTE ", "please", "NOTE ok", "NOTE ok fix it "),
        ("NOTE", "please", "NOTE (", "NOTE (fix it "),
    ] {
        let mut rig = Rig::new(before, 60, 20);
        let session = rig.hold();
        session.show(shown);
        rig.fail();
        rig.desk.edit(|screen| screen.text = edited.to_string());
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "{edited:?}: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{edited:?}");
    }
}

/// The space ahead of a final text comes from the erase's last look, the one
/// behind the backspaces: a word the person typed where the preview stood
/// decides it, and a disturbed look leaves the front unknown.
#[test]
fn the_final_space_follows_the_erases_last_look() {
    for (before, typed, expected) in [
        ("NOTE ", "ok", "NOTE ok fix it "),
        ("NOTE", "(", "NOTE(fix it "),
    ] {
        let mut rig = Rig::new(before, 60, 20);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(rig.desk.text(), "NOTE fix it", "{before:?} before");
        let put = move |keys: &str| match keys.matches(DEL).count() > 1 {
            true => Verdict::TakeWith(typed),
            false => Verdict::Take,
        };
        rig.desk.policy(put);
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{before:?} typed {typed:?}");
    }
    // The person types behind the second marker: that look is disturbed, so
    // nothing is known of the front and the text goes in without a space.
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    let mut markers = 0;
    rig.desk.policy(move |keys| match keys {
        "·" => {
            markers += 1;
            if markers == 2 {
                Verdict::TakeWith("ok")
            } else {
                Verdict::Take
            }
        }
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·okfix it ");
}

/// A kept preview under a new hold or a `dictate` takes gets one space ahead,
/// whether the front ended in a letter or in a space.
#[test]
fn a_kept_preview_under_a_new_take_keeps_one_space() {
    for (front, expected) in [("NOTE", "NOTE fix it "), ("NOTE ", "NOTE fix it ")] {
        let mut rig = Rig::new(front, 60, 20);
        let first = rig.hold();
        first.show("old");
        rig.fail();
        let second = rig.hold();
        second.show("mid");
        assert_eq!(rig.desk.text(), "NOTE mid", "{front:?} during hold");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{front:?} hold: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{front:?} hold");

        let mut rig = Rig::new(front, 60, 20);
        let first = rig.hold();
        first.show("old");
        rig.fail();
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(
            matches!(reply, Reply::Ok(_)),
            "{front:?} dictate: {reply:?}"
        );
        assert_eq!(rig.desk.text(), expected, "{front:?} dictate");
    }
    // The person changed the kept preview before the new hold: the look the
    // erase made decides the space, whether they replaced the preview, kept
    // the front alone, or emptied the box.
    for (edited, during, end) in [
        ("NOTE ok", "NOTE ok mid", "NOTE ok fix it "),
        ("NOTE", "NOTE mid", "NOTE fix it "),
        ("", "mid", "fix it "),
    ] {
        let mut rig = Rig::new("NOTE", 60, 20);
        let first = rig.hold();
        first.show("old");
        rig.fail();
        rig.desk.edit(|screen| screen.text = edited.to_string());
        let second = rig.hold();
        second.show("mid");
        assert_eq!(rig.desk.text(), during, "{edited:?} during hold");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{edited:?}: {reply:?}");
        assert_eq!(rig.desk.text(), end, "{edited:?} hold");
    }
    // A pane without a box: the new take's preview goes behind the kept one
    // as it stands there, with no space and no marker.
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    rig.hold().show("old");
    rig.fail();
    let second = rig.hold();
    second.show("mid");
    assert_eq!(rig.desk.text(), "oldmid", "no box during hold");
    // The first update after the erase is empty: the next one looks again and
    // decides the space from the front.
    let rig = Rig::new("NOTE", 60, 20);
    let first = rig.hold();
    first.show("old");
    rig.fail();
    let second = rig.hold();
    second.show("");
    assert_eq!(rig.desk.text(), "NOTE", "empty first update");
    second.show("mid");
    assert_eq!(rig.desk.text(), "NOTE mid", "after an empty first update");
}

/// Fronts that fill a line, wrap, cut a word or scroll keep the space ahead
/// and come back from `cancel`.
#[test]
fn a_full_wrapped_or_scrolled_front_gets_a_space_and_cancel_restores_it() {
    let single = "a".repeat(24);
    let longer = "b".repeat(60);
    let scrolled: String = (0..12)
        .map(|at| format!("w{at}"))
        .collect::<Vec<_>>()
        .join(" ");
    // Behind a line filled by one single word the box cannot tell a hidden
    // space from one the person took out, so the erase counts none there:
    // `cancel` may leave that one space, and the final text's own space then
    // stands beside it.
    let cases: [(&str, usize, usize, bool); 5] = [
        ("one two three four", 18, 20, false),
        (&single, 24, 20, true),
        (&longer, 24, 20, false),
        ("alpha beta gamma delta epsilon", 24, 20, false),
        (&scrolled, 24, 3, false),
    ];
    for (index, (front, width, height, one_space)) in cases.iter().enumerate() {
        let rig = Rig::new(front, *width, *height);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it"),
            "case {index} during"
        );
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        let cancel = if *one_space {
            format!("{front} ")
        } else {
            front.to_string()
        };
        assert_eq!(rig.desk.text(), cancel, "case {index} cancel");

        let mut rig = Rig::new(front, *width, *height);
        let session = rig.hold();
        session.show("fix it");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "case {index}: {reply:?}");
        let end = if *one_space {
            format!("{front}  fix it ")
        } else {
            format!("{front} fix it ")
        };
        assert_eq!(rig.desk.text(), end, "case {index} final");
    }
}

/// A line that one single word fills to its last column hides the space ahead
/// of a preview the same way with and without that space: taking it out
/// leaves the word and its line break whole on `cancel` and on the final text.
#[test]
fn a_space_taken_out_behind_a_full_word_leaves_the_word_whole() {
    let single = "a".repeat(24);
    let longer = "b".repeat(48);
    let sixty = "q".repeat(60);
    let enter = format!("{}\n", "a".repeat(24));
    let cases = [
        (single.as_str(), 24),
        (longer.as_str(), 24),
        (sixty.as_str(), 60),
        (enter.as_str(), 24),
    ];
    for (front, width) in cases {
        let mut rig = Rig::new(front, width, 20);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it"),
            "{width}×{}: during",
            front.chars().count()
        );
        rig.desk.edit(|screen| {
            assert_eq!(
                screen.text.as_bytes().get(front.len()),
                Some(&b' '),
                "{width}: the space ahead of the preview"
            );
            screen.text.remove(front.len());
        });
        assert_eq!(rig.desk.text(), format!("{front}fix it"), "{width}: edited");
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{width}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it "),
            "{width}: final"
        );

        let rig = Rig::new(front, width, 20);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(|screen| {
            screen.text.remove(front.len());
        });
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), front, "{width}: cancel");
    }
    // A wrap that moved a whole word down still counts its hidden space:
    // without the space the two words would stand together as one.
    let rig = Rig::new("one two three four", 20, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "one two three four fix it");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "one two three four");
}

/// A space that scrolled out of sight counts as typed: growing updates,
/// `cancel`, an emptied preview that comes back and a final text all leave
/// exactly one space.
#[test]
fn a_space_scrolled_out_of_sight_counts_as_typed() {
    let front = "alpha beta gamma delta";
    let words: Vec<String> = (0..90)
        .map(|at| {
            let first = char::from(b'a' + (at / 26) as u8);
            let second = char::from(b'a' + (at % 26) as u8);
            format!("{first}{second}")
        })
        .collect();
    let grow = |count: usize| words[..count].join(" ");
    for height in [2, 3, 8] {
        // Row by row past the box: one row holds eight of these words.
        let rows = height + 2;
        let counts: Vec<usize> = (1..=rows).flat_map(|row| [8 * row - 1, 8 * row]).collect();
        let rig = Rig::new(front, 24, height);
        let session = rig.hold();
        for &count in &counts {
            let preview = grow(count);
            rig.desk.settle();
            session.show(&preview);
            assert_eq!(
                rig.desk.text(),
                format!("{front} {preview}"),
                "height {height}, {count} words"
            );
        }
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), front, "height {height} cancel");

        // An empty answer leaves the grown preview, and the next words keep
        // its one space.
        let rig = Rig::new(front, 24, height);
        let session = rig.hold();
        for &count in &counts {
            let preview = grow(count);
            rig.desk.settle();
            session.show(&preview);
        }
        rig.desk.settle();
        session.show("");
        assert_eq!(
            rig.desk.text(),
            format!("{front} {}", grow(*counts.last().unwrap())),
            "height {height} emptied"
        );
        rig.desk.settle();
        session.show("more text");
        assert_eq!(
            rig.desk.text(),
            format!("{front} more text"),
            "height {height} back"
        );

        // The final text over the grown preview.
        let mut rig = Rig::new(front, 24, height);
        let session = rig.hold();
        for &count in &counts {
            let preview = grow(count);
            rig.desk.settle();
            session.show(&preview);
        }
        rig.desk.settle();
        say(&mut rig, "fix it");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "height {height}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            format!("{front} fix it "),
            "height {height} final"
        );
    }
    // A box two rows high whose visible rows begin at the preview's first word.
    let preview = "fixitnow andmoretext here";
    let rig = Rig::new(front, 24, 2);
    let session = rig.hold();
    session.show(preview);
    assert_eq!(rig.desk.text(), format!("{front} {preview}"));
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), front, "scrolled cancel");

    let mut rig = Rig::new(front, 24, 2);
    let session = rig.hold();
    session.show(preview);
    rig.desk.settle();
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(
        rig.desk.text(),
        format!("{front} fix it "),
        "scrolled final"
    );
}

/// The columns the box uses decide whether a row is full: wide characters and
/// emoji take two, a combining mark none, and `…`, `—` and curly quotes one.
#[test]
fn the_box_columns_decide_whether_a_row_is_full() {
    let dashes = "alpha—beta—gamma—delta—epsilon—zeta—eta—theta—iota—kappa";
    assert_eq!(box_columns(dashes), 56, "56 of 60 columns");
    let cases = [
        (format!("{dashes}\n"), 60, false),
        (format!("{}\n", "…".repeat(85)), 170, false),
        (format!("{}\n", "—".repeat(85)), 170, false),
        (format!("{}\n", "’".repeat(85)), 170, false),
        (format!("{}\n", "…".repeat(170)), 170, true),
        (format!("{}\n", "e\u{301}".repeat(170)), 170, true),
        (format!("{}\n", "e\u{301}".repeat(169)), 170, false),
        (format!("{}\n", "é".repeat(170)), 170, true),
        (format!("{}\n", "é".repeat(169)), 170, false),
        (format!("{}\n", "中".repeat(85)), 170, true),
        (format!("{}\n", "中".repeat(84)), 170, false),
        (format!("{}\n", "😀".repeat(85)), 170, true),
        (format!("{}\n", "😀".repeat(84)), 170, false),
        (
            format!("{}\n", "👨\u{200d}👩\u{200d}👧".repeat(85)),
            170,
            true,
        ),
        (
            format!("{}\n", "👨\u{200d}👩\u{200d}👧".repeat(84)),
            170,
            false,
        ),
        (format!("{}\n", "a".repeat(170)), 170, true),
        (format!("{}\n", "a".repeat(169)), 170, false),
    ];
    for (index, (front, width, space)) in cases.into_iter().enumerate() {
        let mut rig = Rig::new(&front, width, 20);
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "case {index}: {reply:?}");
        let expected = format!("{front}{}fix it ", if space { " " } else { "" });
        assert_eq!(
            rig.desk.text(),
            expected,
            "case {index}: width {width}, {space} space"
        );
    }
}

/// A final text in the middle of the box leans on the text ahead, and a long
/// one stays readable with text behind the cursor.
#[test]
fn a_final_text_in_the_middle_stays_whole_with_text_behind() {
    let mut rig = Rig::new("NOTE more", 60, 20);
    rig.desk.press(&LEFT.repeat(5));
    rig.desk.settle();
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it  more");

    let long: String = (0..150).map(|at| format!("word{at} ")).collect();
    let long = long.trim();
    let mut rig = Rig::new("NOTE more", 60, 20);
    rig.desk.press(&LEFT.repeat(5));
    rig.desk.settle();
    say(&mut rig, long);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("NOTE {long}  more"));

    let mut rig = Rig::new("NOTE", 60, 20);
    say(&mut rig, long);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("NOTE {long} "));
    let calls = held(&rig.desk.calls).clone();
    let first = calls
        .iter()
        .find(|keys| keys.contains("word0"))
        .expect("a text call");
    assert!(first.starts_with("\u{7f} "), "{first:?}");
}

/// A pane without a box and a submitted text get no look, no marker, no space
/// and no journal line.
#[test]
fn a_pane_without_a_box_and_a_submitted_text_get_no_look() {
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let mut rig = Rig::with(screen, Timing::patient());
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "fix it ");
    assert_eq!(*held(&rig.desk.calls), vec!["fix it ".to_string()]);
    assert_eq!(look_lines(&rig), Vec::<String>::new());

    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.delivery_settings.submit = true;
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(*held(&rig.desk.submitted), vec!["fix it".to_string()]);
    assert_eq!(rig.desk.text(), "NOTE");
    assert_eq!(*held(&rig.desk.calls), Vec::<String>::new());
    assert_eq!(look_lines(&rig), Vec::<String>::new());
}

/// A failed look: the text goes in as it is, the reply is ok, and one journal
/// line says why there was no look. A refused marker waits out the timing's
/// one-second retry grace.
#[test]
fn a_failed_look_types_the_text_as_it_is_with_one_journal_line() {
    // The marker is refused: the text goes in without a look.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::Refuse,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEfix it ");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The marker call times out and herdr took it: the look goes on as if
    // taken, and the marker comes off with the text.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::TimeOutTaken,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it ");
    assert!(
        look_lines(&rig).is_empty(),
        "{:?}",
        journalled(&rig.journal)
    );

    // The marker call times out and herdr lost it: the wait ends, the text
    // goes in as it is.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.show_max = Duration::from_millis(150);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::TimeOutLost,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEfix it ");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The marker never shows within the wait.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.show_max = Duration::from_millis(150);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::Ignore,
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEfix it ");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The person typed behind the marker before it showed alone: it stays
    // and the text goes behind what they typed.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys {
        "·" => Verdict::TakeWith("wait "),
        _ => Verdict::Take,
    });
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·wait fix it ");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));

    // The pane shows no box any more while the marker is awaited.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.desk.vanish_after(1);
    say(&mut rig, "fix it");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·fix it ");
    assert_eq!(look_lines(&rig).len(), 1, "{:?}", journalled(&rig.journal));
}

/// The call that types the text fails: the delivery fails as it does today,
/// the text reachable.
#[test]
fn a_failed_text_call_after_the_look_fails_the_delivery() {
    let rig = Rig::new("NOTE", 60, 20);
    rig.desk.policy(|keys| match keys.contains(FINAL) {
        true => Verdict::Refuse,
        false => Verdict::Take,
    });
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE·");
    let lines = journalled(&rig.journal);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("delivery failed:")),
        "{lines:?}"
    );
    assert!(look_lines(&rig).is_empty(), "{lines:?}");
}

/// `[delivery] stt_tags` puts the space ahead of the tag, and the journal and
/// the record hold the text without the space.
#[test]
fn stt_tags_stand_behind_the_space() {
    for (index, (before, expected)) in [
        ("NOTE", "NOTE <stt>fix it</stt> "),
        ("NOTE (", "NOTE (<stt>fix it</stt> "),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = records_dir(&format!("simulated-box-stt-tags-{index}"));
        drop(std::fs::remove_dir_all(&dir));
        let mut rig = Rig::new(before, 60, 20);
        rig.runtime.delivery_settings.stt_tags = true;
        rig.runtime.records = Some(crate::record::Records::new(dir.clone()));
        say(&mut rig, "fix it");
        let reply = rig.dictate();
        assert!(matches!(reply, Reply::Ok(_)), "{before:?}: {reply:?}");
        assert_eq!(rig.desk.text(), expected, "{before:?}");
        let lines = journalled(&rig.journal);
        assert!(
            lines.iter().any(|line| line == "delivering: fix it"),
            "{lines:?}"
        );
        let doc = only_record_in(&dir);
        assert_eq!(doc["transcript"], "fix it", "{before:?}");
        drop(std::fs::remove_dir_all(&dir));
    }
}

/// A refused call with a preview's first characters leaves the marker in the
/// box: the next update still puts the space ahead of the preview.
#[test]
fn a_refused_first_preview_call_still_gets_its_space() {
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    let mut once = true;
    rig.desk.policy(move |keys| {
        if once && keys.contains("fix") {
            once = false;
            Verdict::Refuse
        } else {
            Verdict::Take
        }
    });
    session.show("fix");
    assert_eq!(rig.desk.text(), "NOTE·");
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    say(&mut rig, "fix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE fix it ");
}

/// Where the box cannot tell a hidden space from one the person took out, an
/// erase counts none: the front stays whole.
#[test]
fn a_space_taken_out_where_the_box_cuts_a_word_keeps_the_front_whole() {
    fn drop_space(screen: &mut Screen, at: usize) {
        assert_eq!(screen.text.as_bytes().get(at), Some(&b' '));
        screen.text.remove(at);
    }
    let cases = vec![
        (
            "fix src/daemon/tests/simulated_box.rs".to_string(),
            37,
            "please also",
        ),
        ("漢".repeat(12), 25, "漢字 it"),
        ("漢".repeat(12), 24, "漢字 it"),
        (
            "one two three four".to_string(),
            18,
            "https://example.com/a/b it",
        ),
        ("one two three four".to_string(), 18, "fix it"),
    ];
    for (front, width, preview) in cases {
        let case = format!("{width}: {front:?} {preview:?}");

        let rig = Rig::new(&front, width, 20);
        let session = rig.hold();
        session.show(preview);
        rig.desk.edit(|screen| drop_space(screen, front.len()));
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), front, "{case}: live cancel");

        let rig = Rig::new(&front, width, 20);
        let session = rig.hold();
        session.show(preview);
        rig.fail();
        rig.desk.edit(|screen| drop_space(screen, front.len()));
        rig.cancel();
        assert_eq!(rig.desk.text(), front, "{case}: kept cancel");

        let rig = Rig::new(&front, width, 20);
        let session = rig.hold();
        session.show(preview);
        rig.desk.edit(|screen| drop_space(screen, front.len()));
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            format!("{front} the final words "),
            "{case}: final"
        );
    }
}

/// A wrap that hides the space looks at the text behind the cursor too.
#[test]
fn a_wrapped_space_before_text_behind_is_taken_out() {
    for width in [25, 26] {
        let front = "(alpha beta gamma del";
        let end = "(alpha beta gamma del)";

        let mut screen = Screen::new(front, width, 20);
        screen.behind = ")".to_string();
        let rig = Rig::with(screen, Timing::patient());
        let session = rig.hold();
        session.show("fix");
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert_eq!(rig.desk.text(), end, "{width}: live cancel");

        let mut screen = Screen::new(front, width, 20);
        screen.behind = ")".to_string();
        let rig = Rig::with(screen, Timing::patient());
        let session = rig.hold();
        session.show("fix");
        rig.fail();
        rig.cancel();
        assert_eq!(rig.desk.text(), end, "{width}: kept cancel");

        let mut screen = Screen::new(front, width, 20);
        screen.behind = ")".to_string();
        let mut rig = Rig::with(screen, Timing::patient());
        let session = rig.hold();
        session.show("fix");
        say(&mut rig, FINAL);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{width}: {reply:?}");
        assert_eq!(
            rig.desk.text(),
            "(alpha beta gamma del the final words )",
            "{width}: final"
        );
    }
}

/// A marker that was typed stays tracked while the engine answers empty, so
/// the next look, the final text or `cancel` takes it off.
#[test]
fn a_marker_stays_tracked_after_a_failed_look_and_an_empty_update() {
    for end in ["final", "cancel"] {
        for then in ["", "fix it"] {
            let mut rig = Rig::new("NOTE", 60, 20);
            let session = rig.hold();
            rig.desk.vanish_after(1);
            session.show("you");
            std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
            session.show("");
            assert_eq!(rig.desk.text(), "NOTE·", "{end} then {then:?}");
            if !then.is_empty() {
                session.show(then);
                assert_eq!(rig.desk.text(), "NOTE fix it", "{end} then {then:?}");
            }
            if end == "final" {
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{then:?}: {reply:?}");
                assert_eq!(rig.desk.text(), "NOTE the final words ", "{then:?}");
            } else {
                erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                assert_eq!(rig.desk.text(), "NOTE", "{then:?}");
            }
        }
    }
}

/// A preview that began in a pane nobody could read is unseen: it gets no
/// space ahead, and an erase by count counts every grapheme it typed.
#[test]
fn an_unseen_preview_is_erased_by_the_count_of_what_was_typed() {
    let rig = Rig::new("NOTE", 60, 20);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTEfix it");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTEthe final words ");

    let rig = Rig::new("NOTE", 60, 20);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "NOTE");
}

/// The first call of a new hold over a kept preview is refused: the next
/// update still puts the space ahead.
#[test]
fn a_refused_first_call_over_a_kept_preview_still_gets_its_space() {
    let rig = Rig::new("NOTE", 60, 20);
    rig.hold().show("old words");
    rig.fail();
    let session = rig.hold();
    let mut once = true;
    rig.desk.policy(move |keys| {
        if keys.contains("fix") && std::mem::take(&mut once) {
            Verdict::Refuse
        } else {
            Verdict::Take
        }
    });
    session.show("fix");
    assert_eq!(rig.desk.text(), "NOTE");
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A seen preview in a hidden box is left alone by updates, and the box comes
/// back to the words the server last sent.
#[test]
fn a_hidden_box_keeps_a_seen_preview_and_the_next_update_compares_again() {
    for (keys, during) in [
        ("ok", "NOTE fix itok"),
        ("\u{7f}", "NOTE fix i"),
        ("", "NOTE fix it"),
    ] {
        for empty in [false, true] {
            let mut rig = Rig::new("NOTE", 60, 20);
            let session = rig.hold();
            session.show("fix it");
            assert_eq!(rig.desk.text(), "NOTE fix it");
            rig.desk.vanish_after(0);
            rig.desk.edit(|screen| screen.type_in(keys));
            let calls = held(&rig.desk.calls).len();
            if empty {
                session.show("");
            }
            session.show("more");
            let case = format!("{keys:?} empty={empty}");
            assert_eq!(rig.desk.text(), during, "{case}");
            assert_eq!(
                held(&rig.desk.calls).len(),
                calls,
                "{case}: sent while hidden"
            );
            if keys.is_empty() {
                std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
                session.show("more words");
                assert_eq!(rig.desk.text(), "NOTE more words", "{case}: box back");
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                assert_eq!(rig.desk.text(), "NOTE the final words ", "{case}");
            }
        }
    }
}

/// A preview in a hidden box that the person changed is not erased, and the
/// final text is not typed.
#[test]
fn a_changed_preview_behind_a_returning_box_is_not_erased() {
    for answer in [false, true] {
        let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
        let session = rig.hold();
        session.show("fix it");
        rig.desk.vanish_after(0);
        rig.desk.edit(|screen| screen.type_in(" ok"));
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        if answer {
            session.show("more words");
        }
        assert_eq!(session.has_text(), !answer, "answer={answer}: stopped");
        say(&mut rig, FINAL);
        let reply = rig.finish();
        let Reply::Error(why) = reply else {
            panic!("answer={answer}: {reply:?}")
        };
        assert!(
            why.contains("the input box changed during dictation"),
            "{why}"
        );
        assert!(why.contains(FINAL), "{why}");
        assert_eq!(rig.desk.text(), "NOTE fix it ok", "answer={answer}");
    }
}

/// The final text over a seen preview in a hidden box waits for a box and
/// fails without one, naming where the text is.
#[test]
fn the_final_text_of_a_seen_preview_waits_for_a_box_and_fails_without_one() {
    for submit in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20);
        rig.runtime.delivery_settings.submit = submit;
        rig.runtime.preview_timing.box_max = Duration::from_millis(120);
        rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(rig.desk.text(), "NOTE fix it");
        rig.desk.vanish_after(0);
        let calls = held(&rig.desk.calls).len();
        let lines = journalled(&rig.journal).len();
        say(&mut rig, FINAL);
        let began = std::time::Instant::now();
        let reply = rig.finish();
        let waited = began.elapsed();
        assert!(
            waited >= Duration::from_millis(120),
            "submit={submit}: {waited:?}"
        );
        assert_eq!(held(&rig.desk.calls).len(), calls, "submit={submit}: sent");
        assert!(held(&rig.desk.submitted).is_empty(), "submit={submit}");
        let Reply::Error(why) = reply else {
            panic!("submit={submit}: {reply:?}")
        };
        assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
        assert!(why.contains(FINAL), "{why}");
        assert_eq!(rig.desk.text(), "NOTE fix it", "submit={submit}");
        assert_eq!(
            *held(&rig.desk.toasts),
            [
                "Delivery failed: w1:p1: the live preview could not be erased; press cancel to \
              clear it. The text is in the plugin log"
            ],
            "submit={submit}"
        );
        let added: Vec<String> = journalled(&rig.journal)[lines..].to_vec();
        assert!(
            added
                .iter()
                .any(|line| line.starts_with("preview not erased: pane=w1:p1;")),
            "{added:?}"
        );
        assert!(
            added
                .iter()
                .any(|line| line.starts_with("delivery failed: pane=w1:p1")),
            "{added:?}"
        );
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        rig.cancel();
        assert_eq!(rig.desk.text(), "NOTE", "submit={submit}: cancel");
    }
}

/// A box back during the wait gets the final text as if it never hid, and the
/// read that showed it is the erase's first read.
#[test]
fn a_box_back_during_the_wait_gets_the_final_text_as_usual() {
    // Four fifths of a two-second wait: the test must take that long.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_secs(2);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.vanish_after(0);
    let dir = rig.desk.dir.clone();
    say(&mut rig, FINAL);
    thread::scope(|scope| {
        scope.spawn(move || {
            thread::sleep(Duration::from_millis(1600));
            std::fs::remove_file(dir.join("reads")).unwrap();
        });
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    });
    assert_eq!(rig.desk.text(), "NOTE the final words ");

    // One read of the wait shows the box and the next read fails: the read
    // that showed it is the erase's first read, so no letter typed is lost.
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(200);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.vanish_after(0);
    rig.desk.edit(|screen| screen.type_in(" ok"));
    rig.desk.vanish_after(1);
    say(&mut rig, FINAL);
    let reply = rig.finish();
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
    assert_eq!(rig.desk.erases(), 0);
    assert_eq!(rig.desk.text(), "NOTE fix it ok·");
}

/// `cancel` of a seen preview in a hidden box waits, sends nothing and keeps
/// the preview tracked; a `cancel` once the box is back clears it.
#[test]
fn a_cancel_in_a_hidden_box_leaves_a_seen_preview_tracked() {
    for keys in ["", " ok"] {
        let mut rig = Rig::new("NOTE", 60, 20);
        rig.runtime.preview_timing.box_max = Duration::from_millis(120);
        rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.vanish_after(0);
        rig.desk.edit(|screen| screen.type_in(keys));
        let calls = held(&rig.desk.calls).len();
        let began = std::time::Instant::now();
        erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
        assert!(began.elapsed() >= Duration::from_millis(120), "{keys:?}");
        assert_eq!(held(&rig.desk.calls).len(), calls, "{keys:?}: sent");
        let during = format!("NOTE fix it{keys}");
        assert_eq!(rig.desk.text(), during, "{keys:?}");
        let lines = journalled(&rig.journal);
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("preview not erased: pane=w1:p1;")),
            "{lines:?}"
        );
        assert!(preview_has_text(&rig.runtime, Some(PANE)), "{keys:?}");
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        rig.cancel();
        let expected = if keys.is_empty() {
            "NOTE".to_string()
        } else {
            "NOTE fix it ok".to_string()
        };
        assert_eq!(rig.desk.text(), expected, "{keys:?}: second cancel");
        assert!(!preview_has_text(&rig.runtime, Some(PANE)), "{keys:?}");
    }
}

/// A pane without a box gets every update as one call, and no call for an
/// empty answer.
#[test]
fn a_pane_without_a_box_gets_one_call_per_update_and_none_for_an_empty_answer() {
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    let session = rig.hold();
    session.show("fix it");
    session.show("fix it now");
    session.show("");
    session.show("more");
    assert_eq!(
        *held(&rig.desk.calls),
        vec![
            "fix it".to_string(),
            " now".to_string(),
            format!("{}more", DEL.to_string().repeat(10)),
        ]
    );
    assert_eq!(rig.desk.text(), "more");
    assert_eq!(look_lines(&rig), Vec::<String>::new());
    assert_eq!(journalled(&rig.journal), Vec::<String>::new());
}

/// A preview that began unseen in a pane without a box follows rules 1 to 3
/// once a look finds it whole in a box.
#[test]
fn a_preview_begun_unseen_follows_the_rules_once_a_box_shows_it() {
    let mut rig = Rig::new("", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(100);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "fix it");
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    session.show("more words");
    assert_eq!(rig.desk.text(), "more words");
    rig.desk.vanish_after(0);
    let calls = held(&rig.desk.calls).len();
    session.show("again");
    assert_eq!(rig.desk.text(), "more words");
    assert_eq!(held(&rig.desk.calls).len(), calls);
    let began = std::time::Instant::now();
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert!(began.elapsed() >= Duration::from_millis(100));
    assert_eq!(rig.desk.text(), "more words");
    assert!(preview_has_text(&rig.runtime, Some(PANE)));
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    rig.cancel();
    assert_eq!(rig.desk.text(), "");
}

/// A preview that has stopped waits for a hidden box as a running one does,
/// before the final text and on `cancel`: a box back during the wait is looked
/// at, and one that stays away leaves the preview tracked for `cancel`.
/// Two stopped takes wait out the 200 ms update limit and the hidden box its
/// 120 ms wait, so the test takes over a second.
#[test]
fn a_stopped_preview_waits_for_a_hidden_box() {
    let space_take = |rig: &Rig| {
        let session = rig.hold();
        session.show("fix it");
        rig.desk.press(" ");
        rig.desk.settle();
        session.show("more words");
        rig.desk.settle();
        session.show("more words now");
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "NOTE fmore words");
        assert!(!session.has_text(), "the preview stopped");
    };
    let words_take = |rig: &Rig| {
        let session = rig.hold();
        session.show("fix it");
        rig.desk.edit(|screen| screen.type_in(" ok"));
        session.show("more words");
        assert_eq!(rig.desk.text(), "NOTE fix it ok");
        assert!(!session.has_text(), "the preview stopped");
    };
    let erased_space = vec!["·".to_string(), DEL.to_string().repeat(13)];

    // The final text, the box hidden for two reads with a space behind the
    // stopped preview: the box is back in time and the text replaces it.
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
    rig.runtime.preview_timing.box_max = Duration::from_secs(1);
    space_take(&rig);
    rig.desk.hide_for(2);
    let sent = held(&rig.desk.calls).len();
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
    let mut calls = erased_space.clone();
    calls.extend([
        "·".to_string(),
        DEL.to_string(),
        " the final words ".to_string(),
    ]);
    assert_eq!(&held(&rig.desk.calls)[sent..], calls.as_slice());

    // `cancel` of the same preview: the box is back in time and cleared.
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
    rig.runtime.preview_timing.box_max = Duration::from_secs(1);
    space_take(&rig);
    rig.desk.hide_for(2);
    let lines = journalled(&rig.journal).len();
    let sent = held(&rig.desk.calls).len();
    assert!(rig.go(Way::CancelLive).is_none());
    assert_eq!(rig.desk.text(), "NOTE");
    assert_eq!(&held(&rig.desk.calls)[sent..], erased_space.as_slice());
    assert_eq!(&journalled(&rig.journal)[lines..], Vec::<String>::new());

    // The final text, the box back with words typed in place of the space:
    // the preview was changed, so the text is not typed.
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
    rig.runtime.preview_timing.box_max = Duration::from_secs(1);
    words_take(&rig);
    rig.desk.hide_for(2);
    let sent = held(&rig.desk.calls).len();
    let reply = rig.finish();
    let kept = rig.desk.dir.join("take.wav");
    let Reply::Error(why) = reply else {
        panic!("{reply:?}");
    };
    assert!(
        why.contains("the input box changed during dictation"),
        "{why}"
    );
    assert!(why.contains(FINAL), "{why}");
    assert!(why.contains(&kept.display().to_string()), "{why}");
    assert_eq!(rig.desk.text(), "NOTE fix it ok");
    assert_eq!(
        &held(&rig.desk.calls)[sent..],
        ["·".to_string(), DEL.to_string()].as_slice()
    );

    // `cancel` with the box back and changed: the preview is left in place.
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
    rig.runtime.preview_timing.box_max = Duration::from_secs(1);
    words_take(&rig);
    rig.desk.hide_for(2);
    let lines = journalled(&rig.journal).len();
    let sent = held(&rig.desk.calls).len();
    assert!(rig.go(Way::CancelLive).is_none());
    assert_eq!(rig.desk.text(), "NOTE fix it ok");
    assert_eq!(
        &held(&rig.desk.calls)[sent..],
        ["·".to_string(), DEL.to_string()].as_slice()
    );
    assert_eq!(
        &journalled(&rig.journal)[lines..],
        [preview_left_in_place_line(PANE)].as_slice()
    );

    // The box stays away: nothing is sent, the reply names the preview, and
    // `cancel` once the box is in sight clears the preview.
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
    rig.runtime.preview_timing.box_max = Duration::from_millis(120);
    space_take(&rig);
    rig.desk.vanish_after(0);
    let calls = held(&rig.desk.calls).len();
    let lines = journalled(&rig.journal).len();
    let reply = rig.finish();
    let kept = rig.desk.dir.join("take.wav");
    let Reply::Error(why) = reply else {
        panic!("{reply:?}");
    };
    assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
    assert!(why.contains(FINAL), "{why}");
    assert!(why.contains(&kept.display().to_string()), "{why}");
    assert_eq!(held(&rig.desk.calls).len(), calls, "sent");
    assert_eq!(rig.desk.text(), "NOTE fmore words");
    let toasts = held(&rig.desk.toasts);
    assert!(!toasts.is_empty(), "{toasts:?}");
    assert!(
        toasts
            .iter()
            .all(|toast| toast.contains(PANE) && toast.contains(crate::delivery::NOT_ERASED)),
        "{toasts:?}"
    );
    let added = &journalled(&rig.journal)[lines..];
    assert!(
        added
            .iter()
            .any(|line| line.starts_with("preview not erased: pane=w1:p1;")),
        "{added:?}"
    );
    assert!(
        added
            .iter()
            .any(|line| line.starts_with("delivery failed: pane=w1:p1")
                && line.contains(crate::delivery::NOT_ERASED)),
        "{added:?}"
    );
    drop(std::fs::remove_file(rig.desk.dir.join("reads")));
    rig.cancel();
    assert_eq!(rig.desk.text(), "NOTE", "cancel");
}

/// An empty answer sends nothing, reads nothing, stops nothing, and the first
/// update of a hold still replaces a kept preview.
#[test]
fn an_empty_answer_sends_and_reads_nothing_and_stops_nothing() {
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    let calls = held(&rig.desk.calls).len();
    let reads = rig.desk.reads();
    let lines = journalled(&rig.journal).len();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    assert_eq!(held(&rig.desk.calls).len(), calls);
    assert_eq!(rig.desk.reads(), reads);
    assert_eq!(journalled(&rig.journal).len(), lines);
    session.show("fix it now");
    assert_eq!(rig.desk.text(), "NOTE fix it now");

    // While the box shows something else, an empty answer does not stop it.
    rig.desk
        .edit(|screen| screen.text = "NOTE other".to_string());
    let calls = held(&rig.desk.calls).len();
    let reads = rig.desk.reads();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE other");
    assert_eq!(held(&rig.desk.calls).len(), calls);
    assert_eq!(rig.desk.reads(), reads);
    rig.desk
        .edit(|screen| screen.text = "NOTE fix it now".to_string());
    session.show("more");
    assert_eq!(rig.desk.text(), "NOTE more");

    // An empty first answer types nothing.
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE");
    assert!(held(&rig.desk.calls).is_empty());
    assert_eq!(rig.desk.reads(), 0);
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");

    // A kept preview is still replaced when the first answer is empty.
    let rig = Rig::new("NOTE", 60, 20);
    rig.hold().show("old");
    rig.fail();
    let session = rig.hold();
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE");
    session.show("new");
    assert_eq!(rig.desk.text(), "NOTE new");
}

/// An update that replaces words is one `pane send-text` call, with 256
/// backspaces in each call before the last.
#[test]
fn an_update_that_replaces_words_is_one_call() {
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    let calls = held(&rig.desk.calls).len();
    session.show("more");
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(added, [format!("{}more", DEL.to_string().repeat(6))]);
    assert_eq!(rig.desk.text(), "NOTE more");

    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    let session = rig.hold();
    session.show("fix it");
    let calls = held(&rig.desk.calls).len();
    session.show("more");
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(added, [format!("{}more", DEL.to_string().repeat(6))]);
    assert_eq!(rig.desk.text(), "more");

    let rig = Rig::new("NOTE", 60, 30);
    let session = rig.hold();
    session.show(&"x".repeat(512));
    let calls = held(&rig.desk.calls).len();
    session.show("more");
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(
        added,
        [
            DEL.to_string().repeat(256),
            format!("{}more", DEL.to_string().repeat(256)),
        ]
    );
    assert_eq!(rig.desk.text(), "NOTE more");
}

/// A refused update leaves the box and what is tracked as the call before it
/// left them, and the next update, `cancel` and the final text go on from the
/// old words. Each refused call waits out the timing's one-second retry grace.
#[test]
fn a_refused_update_leaves_the_old_words_and_the_next_update_and_final_go_on() {
    // A refused call for `more`: the next answer goes on from the old words.
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.policy(|keys| match keys.contains(DEL) {
        true => Verdict::Refuse,
        false => Verdict::Take,
    });
    session.show("more");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.policy(|_| Verdict::Take);
    session.show("more text");
    assert_eq!(rig.desk.text(), "NOTE more text");
    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
    assert_eq!(rig.desk.text(), "NOTE");

    // The final text right after a refusal still finds the old preview.
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.policy(|keys| match keys.contains(DEL) {
        true => Verdict::Refuse,
        false => Verdict::Take,
    });
    session.show("more");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.policy(|_| Verdict::Take);
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// A refused batch of a long erasure leaves the prefix the calls before it
/// made stand, and the update, `cancel` and the final text go on from there.
/// Each of the nine refused calls waits out the timing's one-second retry
/// grace, as herdr's full queue would.
#[test]
fn a_refused_batch_of_a_long_erasure_leaves_its_prefix() {
    let old = "x".repeat(600);
    for (refused, left) in [(1, 600), (2, 344), (3, 88)] {
        for next in ["update", "cancel", "final"] {
            let mut rig = Rig::new("NOTE", 60, 30);
            let session = rig.hold();
            session.show(&old);
            assert_eq!(rig.desk.text(), format!("NOTE {old}"));
            let mut accepted = 0;
            let mut hit = false;
            rig.desk.policy(move |keys| {
                if keys.contains(DEL) && (hit || accepted == refused - 1) {
                    hit = true;
                    return Verdict::Refuse;
                }
                if keys.contains(DEL) {
                    accepted += 1;
                }
                Verdict::Take
            });
            session.show("more");
            rig.desk.policy(|_| Verdict::Take);
            let case = format!("refused {refused}, {next}");
            let stood = format!("NOTE {}", "x".repeat(left));
            assert_eq!(rig.desk.text(), stood, "{case}");
            match next {
                "update" => {
                    session.show("more text");
                    assert_eq!(rig.desk.text(), "NOTE more text", "{case}");
                }
                "cancel" => {
                    erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                    assert_eq!(rig.desk.text(), "NOTE", "{case}");
                }
                _ => {
                    say(&mut rig, FINAL);
                    let reply = rig.finish();
                    assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                    assert_eq!(rig.desk.text(), "NOTE the final words ", "{case}");
                }
            }
        }
    }
}

/// A refused first call followed by an empty answer, and a full line with a
/// failed read and empty answers before `again`, leave the marker and the
/// space ahead whole.
#[test]
fn refused_calls_and_empty_answers_leave_the_marker_and_the_space_ahead_whole() {
    // The first call with `you` is refused, an empty answer follows.
    let mut rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    let mut once = true;
    rig.desk.policy(move |keys| {
        if once && keys.contains("you") {
            once = false;
            Verdict::Refuse
        } else {
            Verdict::Take
        }
    });
    session.show("you");
    assert_eq!(rig.desk.text(), "NOTE·");
    session.show("");
    assert_eq!(rig.desk.text(), "NOTE·");
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");

    // A word that fills its line, empty answers and a failed read.
    let front = "a".repeat(24);
    let rig = Rig::new(&front, 24, 20);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), format!("{front} fix it"));
    session.show("");
    rig.desk.vanish_after(0);
    session.show("fix it more");
    assert_eq!(rig.desk.text(), format!("{front} fix it"));
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    session.show("");
    session.show("again");
    assert_eq!(rig.desk.text(), format!("{front} again"));
}

/// After an update call that timed out, no further update sends or reads
/// anything: the erase's look with a marker clears the right one of the two
/// possible previews, in a box that shows all of it, in a scrolled box (the
/// shorter one) and in a pane without a box (an erase by count takes the
/// shorter one). The call may land at once, only after the next answer, or
/// never; `cancel` and the final text both clear it. The late rows hold
/// their call 300 ms in the desk's queue, so the test must take that long.
#[test]
fn a_timed_out_update_sends_nothing_more_until_the_erase_looks_with_a_marker() {
    for (verdict, late, taken) in [
        (Verdict::TimeOutTaken, false, true),
        (Verdict::TimeOutTaken, true, true),
        (Verdict::TimeOutLost, false, false),
    ] {
        for end in ["final", "cancel"] {
            let mut rig = Rig::new("NOTE", 60, 20);
            let session = rig.hold();
            session.show("fix it");
            assert_eq!(rig.desk.text(), "NOTE fix it");
            if late {
                rig.desk
                    .lag(|keys| if keys.contains(DEL) { 300 } else { 0 });
            }
            rig.desk.policy(move |keys| match keys.contains(DEL) {
                true => verdict,
                false => Verdict::Take,
            });
            session.show("more");
            rig.desk.policy(|_| Verdict::Take);
            let case = format!("taken={taken} late={late} {end}");
            let (calls, reads) = (held(&rig.desk.calls).len(), rig.desk.reads());
            for answer in ["more", "fix it now"] {
                session.show(answer);
                assert_eq!(
                    held(&rig.desk.calls).len(),
                    calls,
                    "{case} {answer:?}: sent"
                );
                assert_eq!(rig.desk.reads(), reads, "{case} {answer:?}: read");
            }
            let after = if taken { "NOTE more" } else { "NOTE fix it" };
            assert_eq!(rig.desk.text(), after, "{case}");
            rig.desk.lag(|_| 0);
            if end == "final" {
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                assert_eq!(rig.desk.text(), "NOTE the final words ", "{case}");
            } else {
                erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                assert_eq!(rig.desk.text(), "NOTE", "{case}");
            }
        }
    }

    for end in ["final", "cancel"] {
        let mut rig = Rig::new("NOTE ok", 11, 1);
        let session = rig.hold();
        session.show("please fix it");
        rig.desk.policy(|keys| match keys.contains(DEL) {
            true => Verdict::TimeOutTaken,
            false => Verdict::Take,
        });
        session.show("fix it");
        rig.desk.policy(|_| Verdict::Take);
        assert_eq!(rig.desk.text(), "NOTE ok fix it");
        let calls = held(&rig.desk.calls).len();
        session.show("fix it now");
        assert_eq!(rig.desk.text(), "NOTE ok fix it", "{end}: next answer");
        assert_eq!(held(&rig.desk.calls).len(), calls, "{end}: sent");
        if end == "final" {
            say(&mut rig, FINAL);
            let reply = rig.finish();
            assert!(matches!(reply, Reply::Ok(_)), "{end}: {reply:?}");
            assert_eq!(rig.desk.text(), "NOTE ok the final words ", "{end}");
        } else {
            erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
            assert_eq!(rig.desk.text(), "NOTE ok", "{end}");
        }
    }

    for (shell, before, after) in [
        (true, "git add ", "git add the final words "),
        (false, "NOTE ", "NOTE the final words "),
    ] {
        for end in ["final", "cancel"] {
            let mut screen = Screen::new(before, 60, 20);
            if shell {
                screen.shell = Some("$ ls\nsrc  tests\n".to_string());
            }
            let mut rig = Rig::with(screen, Timing::patient());
            if !shell {
                rig.desk.vanish_after(0);
            }
            let session = rig.hold();
            session.show("fix it");
            rig.desk.policy(|keys| match keys.contains(DEL) {
                true => Verdict::TimeOutTaken,
                false => Verdict::Take,
            });
            session.show("more");
            rig.desk.policy(|_| Verdict::Take);
            let case = format!("no box shell={shell} {end}");
            assert_eq!(rig.desk.text(), format!("{before}more"), "{case}");
            for answer in ["more", "more text", ""] {
                let (calls, reads) = (held(&rig.desk.calls).len(), rig.desk.reads());
                session.show(answer);
                assert_eq!(
                    rig.desk.text(),
                    format!("{before}more"),
                    "{case} {answer:?}"
                );
                assert_eq!(
                    held(&rig.desk.calls).len(),
                    calls,
                    "{case} {answer:?}: sent"
                );
                assert_eq!(rig.desk.reads(), reads, "{case} {answer:?}: read");
            }
            if end == "final" {
                say(&mut rig, FINAL);
                let reply = rig.finish();
                assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
                assert_eq!(rig.desk.text(), after, "{case}");
            } else {
                erase_previews(&rig.runtime, &preview_sessions(&rig.runtime), Some(PANE));
                assert_eq!(rig.desk.text(), before, "{case}");
            }
        }
    }
}

/// An update types at most 700 new characters: what does not fit is not
/// tracked as typed and comes with the next answers, or with the final text.
#[test]
fn an_update_types_at_most_700_new_characters_and_the_next_answers_bring_the_rest() {
    let preview = "x".repeat(40);
    let full = format!("{preview}{}", " a".repeat(1000));
    let new_chars = |keys: &str| keys.chars().filter(|c| *c != DEL).count();
    let within = |keys: &str| new_chars(keys) <= 700;

    let mut rig = Rig::new("NOTE", 60, 600);
    let session = rig.hold();
    session.show(&preview);
    assert_eq!(rig.desk.text(), format!("NOTE {preview}"));
    rig.desk.vanish_after(0);
    session.show(&full);
    assert_eq!(rig.desk.text(), format!("NOTE {preview}"), "hidden");
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    let mut shown = preview.len();
    for round in 0..3 {
        let calls = held(&rig.desk.calls).len();
        session.show(&full);
        let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
        assert_eq!(added.len(), 1, "round {round}: one call");
        assert!(
            within(&added[0]),
            "round {round}: {} new",
            new_chars(&added[0])
        );
        shown += new_chars(&added[0]);
        assert_eq!(
            rig.desk.text(),
            format!("NOTE {}", &full[..shown]),
            "round {round}"
        );
    }
    assert_eq!(shown, full.len());
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
    assert!(held(&rig.desk.calls).iter().all(|keys| within(keys)));

    let mut rig = Rig::new("NOTE", 60, 600);
    let session = rig.hold();
    session.show(&preview);
    rig.desk.vanish_after(0);
    session.show(&full);
    std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
    session.show(&full);
    assert_eq!(
        rig.desk.text(),
        format!("NOTE {}", &full[..preview.len() + 700])
    );
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");

    let mut rig = Rig::new("NOTE", 60, 600);
    let session = rig.hold();
    session.show("short words");
    let calls = held(&rig.desk.calls).len();
    session.show(&full);
    let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
    assert_eq!(added.len(), 1, "replace: one call");
    assert_eq!(new_chars(&added[0]), 700, "replace: new characters");
    assert_eq!(rig.desk.text(), format!("NOTE {}", &full[..700]));
    for shown in [1400, full.len()] {
        session.show(&full);
        assert_eq!(rig.desk.text(), format!("NOTE {}", &full[..shown]));
    }
    say(&mut rig, FINAL);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// The erase's wait for a box counts the time of its first read, and waits
/// for a read under way when it ends: a herdr whose read takes 300 ms against
/// a 100 ms wait is read once, not twice. The test must take that read's time.
#[test]
fn the_erase_wait_counts_the_first_read() {
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(100);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    let herdr = rig.runtime.herdr_binary.clone();
    let log = rig.desk.dir.join("readlog");
    crate::script_fixture::write_executable(
        std::path::Path::new(&herdr),
        &format!("#!/bin/sh\nprintf x >> {log:?}\nsleep 0.3\nexit 1\n"),
    );
    say(&mut rig, FINAL);
    let before = rig.desk.reads();
    let began = std::time::Instant::now();
    let reply = rig.finish();
    let waited = began.elapsed();
    assert_eq!(
        rig.desk.reads() - before,
        1,
        "the first read's time is in the wait"
    );
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A script whose graphemes take several characters each and a text without a
/// space: an update types at most 700 new characters, counted in characters
/// and not graphemes, so the preview folds nothing and what does not fit comes
/// with the next answers until it is whole.
#[test]
fn an_update_types_at_most_700_new_characters_of_any_script() {
    let hindi = |words: usize| {
        let all = [
            "नमस्ते",
            "दुनिया",
            "यह",
            "हिंदी",
            "में",
            "बोलना",
            "प्रोग्राम",
            "अच्छा",
            "है",
        ];
        (0..words)
            .map(|at| all[at % all.len()])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let cjk = |count: usize| {
        "今日天気我們去公園散步然後回家吃飯看書寫字"
            .chars()
            .cycle()
            .take(count)
            .collect::<String>()
    };
    let new_chars = |keys: &str| keys.chars().filter(|c| *c != DEL).count();
    for (name, preview, full) in [
        ("hindi", hindi(3), hindi(164)),
        ("no spaces", cjk(40), cjk(2100)),
        (
            "emoji",
            "ok 👍🏽".to_string(),
            format!("ok 👍🏽 {}", "👨‍👩‍👧‍👦".repeat(200)),
        ),
        (
            "combining",
            "a".repeat(40),
            format!("{}x\u{301}{}", "a".repeat(699), "b".repeat(500)),
        ),
    ] {
        let mut rig = Rig::new("NOTE", 60, 900);
        let session = rig.hold();
        session.show(&preview);
        rig.desk.vanish_after(0);
        session.show(&full);
        assert_eq!(rig.desk.text(), format!("NOTE {preview}"), "{name}: hidden");
        std::fs::remove_file(rig.desk.dir.join("reads")).unwrap();
        let whole = format!("NOTE {full}");
        let mut was = rig.desk.text().chars().count();
        for round in 0..10 {
            if rig.desk.text() == whole {
                break;
            }
            let calls = held(&rig.desk.calls).len();
            session.show(&full);
            let added: Vec<String> = held(&rig.desk.calls)[calls..].to_vec();
            assert_eq!(added.len(), 1, "{name} round {round}: one call");
            let added = new_chars(&added[0]);
            assert!(
                added > 0 && added <= 700,
                "{name} round {round}: {added} new characters"
            );
            let box_ = rig.desk.text();
            assert!(
                whole.starts_with(&box_),
                "{name} round {round}: box {box_:?} is not the start of the text"
            );
            assert!(
                box_.chars().count() > was,
                "{name} round {round}: the preview stopped at {} characters",
                box_.chars().count()
            );
            was = box_.chars().count();
        }
        assert_eq!(rig.desk.text(), whole, "{name}: the preview caught up");
        say(&mut rig, FINAL);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{name}: {reply:?}");
        assert_eq!(rig.desk.text(), "NOTE the final words ", "{name}");
    }
}

/// A final text whose graphemes take several characters each goes in pieces
/// under the fold's length too: 256 family emoji are 1792 characters.
#[test]
fn a_long_final_text_of_multi_character_graphemes_is_not_folded() {
    let long = "👨‍👩‍👧‍👦".repeat(300);
    let mut rig = Rig::new(BEFORE, 60, 8);
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(long.clone()))));
    rig.hold().show(PREVIEW);
    let reply = rig.deliver();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), format!("{BEFORE}{long} "));
}

/// An update takes a read of the box as in step only when it shows the text it
/// tracks: a box that still works off the last erase does not make the next
/// answer erase the person's text, and a space the person typed behind the
/// preview still lets an answer that only adds words in. Each slow row waits
/// out a 200 ms lag on the box's calls with backspaces.
#[test]
fn an_update_takes_only_a_read_of_the_tracked_text_and_a_typed_space_still_lets_an_add_in() {
    for (before, width, first, second, third, after, end) in [
        (
            "KEEP ALL",
            60,
            "fix the the bug",
            "fix the bug",
            "please look at it",
            "KEEP ALL please look at it",
            "KEEP ALL the final words ",
        ),
        (
            "NOTE OK",
            60,
            "fix it now",
            "fix it",
            "more words",
            "NOTE OK more words",
            "NOTE OK the final words ",
        ),
        (
            "KEEP ALL",
            20,
            "fix the the bug",
            "fix the bug",
            "please look at it",
            "KEEP ALL please look at it",
            "KEEP ALL the final words ",
        ),
    ] {
        let case = format!("{before:?} {width}: {second:?}");
        let rig = Rig::new(before, width, 20);
        let session = rig.hold();
        session.show(first);
        rig.desk.settle();
        rig.desk
            .lag(|keys| if keys.contains(DEL) { 200 } else { 0 });
        session.show(second);
        session.show(third);
        rig.desk.settle();
        rig.desk.lag(|_| 0);
        assert_eq!(rig.desk.text(), after, "{case}");
        assert!(session.has_text(), "{case}: the preview stopped");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
        assert_eq!(rig.desk.text(), end, "{case}: final");
    }

    // A space typed behind the preview does not show, and an answer that only
    // adds words still goes in behind it.
    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.press(" ");
    rig.desk.settle();
    session.show("fix it now");
    assert_eq!(rig.desk.text(), "NOTE fix it  now");
    assert!(session.has_text());
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// An answer that differs from a seen preview only in its spaces is not sent:
/// nothing is read or sent, the preview goes on, and the next answer with
/// another letter in it brings the new spaces.
#[test]
fn an_answer_that_only_changes_spaces_of_a_seen_preview_is_not_sent() {
    for (width, first, second, third, end) in [
        (
            60,
            "the web site",
            "the website",
            "the website is down",
            "NOTE the website is down",
        ),
        (
            60,
            "the website",
            "the web site",
            "the web site is down",
            "NOTE the web site is down",
        ),
        (
            12,
            "the web site",
            "the website",
            "the website is down",
            "NOTE the website is down",
        ),
        (
            12,
            "the website",
            "the web site",
            "the web site is down",
            "NOTE the web site is down",
        ),
    ] {
        for slow in [false, true] {
            let timing = if slow {
                Timing::patient()
            } else {
                Timing::hasty()
            };
            let rig = Rig::with(Screen::new("NOTE", width, 20), timing);
            if slow {
                rig.desk
                    .lag(|keys| if keys.contains(DEL) { 200 } else { 0 });
            }
            let session = rig.hold();
            let case = format!("{width} slow={slow}: {first:?} -> {second:?}");
            session.show(first);
            rig.desk.settle();
            assert_eq!(rig.desk.text(), format!("NOTE {first}"), "{case}");
            let (calls, reads) = (held(&rig.desk.calls).len(), rig.desk.reads());
            session.show(second);
            rig.desk.settle();
            assert_eq!(rig.desk.text(), format!("NOTE {first}"), "{case}: box");
            assert_eq!(held(&rig.desk.calls).len(), calls, "{case}: call");
            assert_eq!(rig.desk.reads(), reads, "{case}: read");
            assert!(session.has_text(), "{case}: the preview stopped");
            session.show(third);
            rig.desk.settle();
            rig.desk.lag(|_| 0);
            assert_eq!(rig.desk.text(), end, "{case}: third");
        }
    }
}

/// A space typed behind the preview does not show. An answer that replaces
/// words goes in, and its backspaces take the space with the preview's letters;
/// the answer after finds no tracked text, leaves the box alone and stops the
/// preview after the update limit, 200 ms here; the final text still finds the
/// preview behind that one space.
#[test]
fn a_space_taken_by_the_previews_backspaces_stops_the_preview_and_the_final_text_replaces_it() {
    let rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty());
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.press(" ");
    rig.desk.settle();
    session.show("more words");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fmore words");
    assert!(session.has_text(), "the preview goes on");
    let calls = held(&rig.desk.calls).len();
    session.show("more words now");
    assert_eq!(rig.desk.text(), "NOTE fmore words", "the second answer");
    assert_eq!(held(&rig.desk.calls).len(), calls, "the second answer sent");
    assert!(!session.has_text(), "the preview stopped");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// Before the preview was seen in a box, an answer that only changes its
/// spaces is sent like any other; once seen, it is left alone, also while the
/// box is hidden.
#[test]
fn a_space_only_answer_is_sent_in_a_pane_without_a_box_and_skipped_in_a_hidden_one() {
    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let rig = Rig::with(screen, Timing::patient());
    let session = rig.hold();
    session.show("the web site");
    assert_eq!(rig.desk.text(), "the web site");
    let calls = held(&rig.desk.calls).len();
    session.show("the website");
    assert_eq!(rig.desk.text(), "the website");
    assert_eq!(
        &held(&rig.desk.calls)[calls..],
        [format!("{}{}", DEL.to_string().repeat(5), "site")],
        "the answer went in"
    );

    let rig = Rig::new("NOTE", 60, 20);
    let session = rig.hold();
    session.show("the web site");
    assert_eq!(rig.desk.text(), "NOTE the web site");
    rig.desk.vanish_after(0);
    let (calls, reads) = (held(&rig.desk.calls).len(), rig.desk.reads());
    session.show("the website");
    assert_eq!(rig.desk.text(), "NOTE the web site");
    assert_eq!(held(&rig.desk.calls).len(), calls, "sent while hidden");
    assert_eq!(rig.desk.reads(), reads, "read while hidden");
    assert!(session.has_text(), "the preview stopped");
}

/// A take that ends right after a word was dropped, split or joined in a box
/// that shows only its last lines: the person's text stands whole. A final
/// text that cannot tell the preview is held back and reported.
#[test]
fn a_split_join_or_dropped_word_ending_a_take_in_a_scrolled_box_keeps_the_persons_text_whole() {
    let split = "please look at the website and the readme and the website";
    let joined = "please look at the web site and the readme and the website";
    for (first, second, before_final, end) in [
        (split, joined, split, None),
        (joined, split, joined, None),
        (
            "fix the the bug",
            "fix the bug",
            "fix the bug",
            Some("NOTE the final words "),
        ),
    ] {
        let rig = Rig::new("NOTE", 12, 1);
        let session = rig.hold();
        session.show(first);
        rig.desk.settle();
        session.show(second);
        rig.desk.settle();
        assert_eq!(
            rig.desk.text(),
            format!("NOTE {before_final}"),
            "{first:?} -> {second:?}: box before the final text"
        );
        let reply = rig.finish();
        match end {
            Some(end) => {
                assert!(matches!(reply, Reply::Ok(_)), "{first:?}: {reply:?}");
                assert_eq!(rig.desk.text(), end, "{first:?}: final");
            }
            None => {
                let kept = rig.desk.dir.join("take.wav");
                let refused = Reply::Error(format!(
                    "could not deliver to {PANE} (the input box changed during dictation) — \
                     the take is kept at {}; text: {FINAL}",
                    kept.display()
                ));
                assert_eq!(reply, refused, "{first:?}: the final text is held back");
                assert_eq!(
                    rig.desk.text(),
                    format!("NOTE {first}"),
                    "{first:?}: the person's text"
                );
            }
        }
    }
}

/// The first answer of a new hold still replaces a preview kept from an earlier
/// take, also when it differs from it only in its spaces.
#[test]
fn the_first_answer_of_a_new_hold_replaces_a_kept_preview_even_when_only_spaces_change() {
    for (kept, first) in [
        ("the web site", "the website"),
        ("the website", "the web site"),
    ] {
        let case = format!("{kept:?} -> {first:?}");
        let rig = Rig::new("NOTE", 60, 20);
        rig.hold().show(kept);
        rig.fail();
        let session = rig.hold();
        session.show(first);
        assert_eq!(rig.desk.text(), format!("NOTE {first}"), "{case}");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{case}: {reply:?}");
        assert_eq!(rig.desk.text(), "NOTE the final words ", "{case}: final");
    }
}

/// A scrolled box that still shows the text from before an erase is read
/// again, so a word the server joined and one it changed out of sight cost the
/// person no letter. Once the box has the erase and the preview is up to date,
/// the next answers go in. Each slow row waits out a 200 ms lag on the
/// backspaces.
#[test]
fn a_scrolled_box_that_shows_the_text_before_an_erase_is_read_again() {
    let rig = Rig::new("NOTE", 24, 1);
    let session = rig.hold();
    session.show("fix the the parser then open the web site");
    rig.desk.settle();
    rig.desk
        .lag(|keys| if keys.contains(DEL) { 200 } else { 0 });
    session.show("fix the the parser then open the website");
    session.show("fix the parser then open the website");
    session.show("fix the parser then open the website now please and run the tests");
    rig.desk.settle();
    rig.desk.lag(|_| 0);
    assert_eq!(
        rig.desk.text(),
        "NOTE fix the parser then open the website now please and run the tests"
    );
    assert!(session.has_text(), "the preview stopped");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");

    // The box shows the erase with its spaces; nobody typed.
    let rig = Rig::new("NOTE", 24, 1);
    let session = rig.hold();
    session.show("fix the the parser then open the web site");
    rig.desk.settle();
    rig.desk
        .lag(|keys| if keys.contains(DEL) { 200 } else { 0 });
    session.show("fix the parser then open the website");
    rig.desk.settle();
    session.show("fix the parser then open the website now");
    rig.desk.settle();
    session.show("fix the parser then open the web page now");
    rig.desk.settle();
    session.show("fix the parser then open the web page now please");
    rig.desk.settle();
    rig.desk.lag(|_| 0);
    assert!(session.has_text(), "the preview stopped");
    assert_eq!(
        rig.desk.text(),
        "NOTE fix the parser then open the web page now please"
    );
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// A hidden box from the start is probed once, toasted once while the
/// recording runs, and its final text waits for the box.
#[test]
fn a_hidden_box_probes_once_toasts_once_and_parks_the_final_text() {
    let rig = Rig::new("NOTE", 60, 20).claude();
    rig.desk.hide_for(1_000_000);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(*held(&rig.desk.calls), vec!["•".to_string()]);
    assert_eq!(
        held(&rig.desk.toasts).len(),
        1,
        "{:?}",
        held(&rig.desk.toasts)
    );
    assert!(held(&rig.desk.toasts)[0].contains("w1:p1"));
    let calls = held(&rig.desk.calls).len();
    session.show("fix it more");
    assert_eq!(
        held(&rig.desk.calls).len(),
        calls,
        "no second preview probe"
    );
    assert_eq!(held(&rig.desk.toasts).len(), 1, "one toast per take");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(
        &held(&rig.desk.calls)[calls..],
        ["•".to_string()],
        "only the probe before the final text"
    );
    assert_eq!(held(&rig.desk.toasts).len(), 1, "still one toast");
    assert_eq!(rig.parked(PANE), 1);
    assert_eq!(rig.desk.text(), "NOTE", "nothing typed while hidden");
    assert!(journalled(&rig.journal)
        .iter()
        .any(|line| line == "delivering: the final words"));
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE the final words ");
    assert_eq!(rig.parked(PANE), 0);
}

/// A dictated `1` with no place to type never reaches the permission
/// prompt; once the box shows it holds `1 `.
#[test]
fn a_dictated_1_with_no_box_never_reaches_the_prompt() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "1");
    rig.desk.hide_for(1_000_000);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(*held(&rig.desk.calls), vec!["•".to_string()]);
    assert_eq!(rig.parked(PANE), 1);
    assert_eq!(rig.desk.text(), "NOTE", "1 never reached the prompt");
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE 1 ");
    assert_eq!(rig.parked(PANE), 0);
}

/// A question dialog has a text field the probe shows; the preview
/// goes into it by count and the final words replace it, with no toast.
#[test]
fn a_question_dialog_gets_the_probe_and_the_words_and_no_toast() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    rig.desk.hide_field_for(1_000_000);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(
        *held(&rig.desk.calls),
        vec!["•".to_string(), DEL.to_string(), "fix it".to_string()]
    );
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "fix it");
    assert!(held(&rig.desk.toasts).is_empty());
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "the final words ");
    assert!(held(&rig.desk.toasts).is_empty(), "no toast in a dialog");
    assert_eq!(rig.parked(PANE), 0);
}

/// A box out of sight after the first preview text (ctrl+o, or a
/// search field in its place) is not probed, raises one toast, parks the final
/// text, and leaves the search field empty.
#[test]
fn a_hidden_box_after_the_preview_is_not_probed_and_parks_the_final_text() {
    for field in [false, true] {
        let rig = Rig::new("NOTE", 60, 20).claude();
        let session = rig.hold();
        session.show("fix it");
        assert_eq!(rig.desk.text(), "NOTE fix it");
        if field {
            rig.desk.hide_field_for(1_000_000);
        } else {
            rig.desk.hide_for(1_000_000);
        }
        let calls = held(&rig.desk.calls).len();
        session.show("fix it now");
        assert_eq!(held(&rig.desk.calls).len(), calls, "field={field}: sent");
        assert_eq!(held(&rig.desk.toasts).len(), 1, "field={field}: toast");
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "field={field}: {reply:?}");
        assert_eq!(held(&rig.desk.calls).len(), calls, "field={field}: probed");
        assert_eq!(rig.parked(PANE), 1, "field={field}");
        assert_eq!(rig.desk.text(), "NOTE fix it", "field={field}");
        assert_eq!(held(&rig.desk.toasts).len(), 1, "field={field}");
        if field {
            assert_eq!(
                rig.desk.field_text(PANE),
                "",
                "the search field stays empty"
            );
        }
        rig.desk.show_box();
        rig.park_done();
        assert_eq!(rig.desk.text(), "NOTE the final words ", "field={field}");
        assert_eq!(rig.parked(PANE), 0, "field={field}");
    }
}

/// A parked text in pane A goes in before a later take's preview and
/// final text; a dictation into pane B goes in as always meanwhile.
#[test]
fn a_parked_text_goes_in_before_a_later_preview_and_its_final_text() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.desk.add_pane("w1:p2", Screen::new("TOP", 60, 20));
    rig.desk.hide_on(PANE, 1_000_000, false);
    say(&mut rig, "first parked text");
    let reply = rig.take();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
        "second words".to_string(),
    ))));
    let reply = rig.take_on("w1:p2");
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text_of("w1:p2"), "TOP second words ");
    rig.desk.show_box();
    let session = rig.hold();
    let calls = held(&rig.desk.calls).len();
    session.show("draft words");
    assert_eq!(
        held(&rig.desk.calls).len(),
        calls,
        "the preview waits behind the parked text"
    );
    assert_eq!(rig.desk.text(), "NOTE");
    rig.park();
    assert_eq!(rig.desk.text(), "NOTE first parked text ");
    session.show("draft words");
    assert_eq!(rig.desk.text(), "NOTE first parked text draft words");
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
        FINAL.to_string()
    ))));
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE first parked text the final words ");
    let all = held(&rig.desk.calls).clone();
    let at = |needle: &str| {
        all.iter()
            .position(|call| call.contains(needle))
            .unwrap_or_else(|| panic!("{needle} in {all:?}"))
    };
    assert!(at("first parked text") < at("draft words"), "{all:?}");
    assert!(
        at("draft words")
            < all
                .iter()
                .rposition(|call| call.contains(FINAL))
                .expect("final"),
        "{all:?}"
    );
}

/// `cancel` drops a parked text with a journal line and answers as
/// today; it never goes in when the box comes back; with the box back before
/// `cancel` its preview is erased too.
#[test]
fn cancel_drops_a_parked_text_and_its_preview() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(120);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    let recorder = silent_recorder();
    let lines = journalled(&rig.journal).len();
    let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
    assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
    assert_eq!(rig.parked(PANE), 0);
    let added = journalled(&rig.journal)[lines..].to_vec();
    assert!(
        added
            .iter()
            .any(|line| line.starts_with("parked text dropped: pane=w1:p1")),
        "{added:?}"
    );
    assert!(
        preview_has_text(&rig.runtime, Some(PANE)),
        "the preview stays tracked while the box is hidden"
    );
    let started = answer(
        &request(
            "dictate",
            br#"{"focused_pane_id":"w1:p1","focused_pane_agent":"claude"}"#,
        ),
        &recorder,
        &rig.runtime,
    )
    .0;
    assert_eq!(started, Reply::Ok("recording for w1:p1".to_string()));
    drop(recorder.cancel());
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    assert!(!rig.desk.text().contains(FINAL));

    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(120);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    rig.desk.show_box();
    let recorder = silent_recorder();
    let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
    assert_eq!(reply, Reply::Ok("nothing to cancel".to_string()));
    assert_eq!(rig.parked(PANE), 0);
    assert_eq!(rig.desk.text(), "NOTE");
    assert!(!rig.desk.text().contains(FINAL));
}

/// The person typed ` ok` behind the parked preview: the box stays as
/// they left it and the changed-box toast says where the text is.
#[test]
fn a_changed_box_after_the_park_stays_and_the_toast_says_where_the_text_is() {
    let rig = Rig::new("NOTE", 60, 20).claude();
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    rig.desk.show_box();
    rig.desk.press(" ok");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it ok");
    rig.park();
    assert_eq!(rig.desk.text(), "NOTE fix it ok");
    assert_eq!(rig.parked(PANE), 0);
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 2, "{toasts:?}");
    let changed = toasts.last().expect("the changed-box toast");
    assert!(changed.contains("w1:p1"), "{changed}");
    assert_ne!(&toasts[0], changed, "{toasts:?}");
    let lines = journalled(&rig.journal);
    assert!(
        lines
            .iter()
            .any(|line| line == "delivering: the final words"),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("delivery failed: pane=w1:p1")
                && line.contains("the input box changed during dictation")),
        "{lines:?}"
    );
}

/// Another agent and a shell pane keep today's calls, byte for byte.
#[test]
fn another_agent_and_a_shell_pane_keep_todays_calls() {
    let mut rig = Rig::new("NOTE", 60, 20);
    rig.runtime.preview_timing.box_max = Duration::from_millis(120);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    let calls = held(&rig.desk.calls).clone();
    let toasts = held(&rig.desk.toasts).len();
    let reply = rig.finish();
    assert_eq!(*held(&rig.desk.calls), calls, "no probe for another agent");
    assert_eq!(held(&rig.desk.toasts).len(), toasts + 1);
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(why.contains(crate::delivery::NOT_ERASED), "{why}");
    assert_eq!(rig.parked(PANE), 0);
    assert_eq!(rig.desk.text(), "NOTE fix it");

    let mut screen = Screen::new("", 60, 20);
    screen.shell = Some("$ ls\nsrc  tests\n".to_string());
    let mut rig = Rig::with(screen, Timing::patient());
    rig.runtime.recognition = Ok(Box::new(crate::stt::tests_support::Fake(Ok(
        FINAL.to_string()
    ))));
    let reply = rig.take();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(*held(&rig.desk.calls), vec![format!("{FINAL} ")]);
    assert_eq!(rig.desk.text(), format!("{FINAL} "));
}

/// One failed read while parked ends nothing; a closed pane ends the
/// wait with one journal line, one toast and no further reads.
#[test]
fn a_closed_pane_ends_the_park_and_one_failed_read_does_not() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "a parked text");
    rig.desk.hide_for(1_000_000);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    let lines = journalled(&rig.journal).len();
    let toasts = held(&rig.desk.toasts).len();
    rig.desk.vanish_after(0);
    rig.park();
    assert_eq!(rig.parked(PANE), 1, "a failed read ends nothing");
    assert_eq!(journalled(&rig.journal).len(), lines);
    assert_eq!(held(&rig.desk.toasts).len(), toasts);
    std::fs::remove_file(rig.desk.dir.join("reads")).expect("reads back");
    rig.desk.close_pane();
    rig.park();
    assert_eq!(rig.parked(PANE), 0);
    let added = journalled(&rig.journal)[lines..].to_vec();
    assert_eq!(added.len(), 1, "{added:?}");
    assert!(
        added[0].starts_with("delivery failed: pane=w1:p1"),
        "{added:?}"
    );
    let now = held(&rig.desk.toasts).clone();
    assert_eq!(now.len(), toasts + 1, "{now:?}");
    assert!(now.last().unwrap().contains("w1:p1"), "{now:?}");
    let reads = rig.desk.reads();
    rig.park_done();
    assert_eq!(rig.desk.reads(), reads, "no read after the pane is gone");
}

/// The daemon's stop does not wait for a parked text, which is in
/// the journal and nowhere else.
#[test]
fn the_stop_leaves_a_parked_text_in_the_journal_and_returns_at_once() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "a parked text");
    rig.desk.hide_for(1_000_000);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    let lines = journalled(&rig.journal);
    assert!(
        lines.iter().any(|line| line == "delivering: a parked text"),
        "{lines:?}"
    );
    let recorder = silent_recorder();
    let began = std::time::Instant::now();
    finish_on_shutdown(&recorder, &rig.runtime);
    // The parked thread waits a second between ticks; the stop must not wait.
    assert!(
        began.elapsed() < Duration::from_millis(900),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(rig.parked(PANE), 1, "in memory only until the box shows");
    assert!(
        !journalled(&rig.journal)
            .iter()
            .any(|line| line.starts_with("delivery failed:")),
        "{:?}",
        journalled(&rig.journal)
    );
    rig.desk.show_box();
    rig.park_done();
}

/// A final text whose pane cannot be read for longer than the limit parks and
/// sends nothing; it goes in once the reads work and the box shows.
#[test]
fn a_final_text_whose_reads_keep_failing_parks_and_goes_in_when_the_box_shows() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(60);
    say(&mut rig, "1");
    rig.desk.vanish_after(0);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert!(held(&rig.desk.calls).is_empty(), "nothing sent blind");
    assert_eq!(rig.desk.text(), "NOTE");
    assert_eq!(rig.parked(PANE), 1);
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert!(
        toasts[0].starts_with("Dictation still active: w1:p1"),
        "{toasts:?}"
    );
    std::fs::remove_file(rig.desk.dir.join("reads")).expect("reads back");
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE 1 ");
    assert_eq!(rig.parked(PANE), 0);
}

/// A preview whose pane cannot be read for longer than the limit sends
/// nothing and raises the take's toast; once the reads work the next answer
/// goes in.
#[test]
fn a_preview_whose_reads_keep_failing_sends_nothing_until_they_work() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(60);
    rig.desk.vanish_after(0);
    let session = rig.hold();
    session.show("fix it");
    assert!(held(&rig.desk.calls).is_empty(), "nothing sent blind");
    assert_eq!(rig.desk.text(), "NOTE");
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert!(
        toasts[0].starts_with("Dictation still active: w1:p1"),
        "{toasts:?}"
    );
    std::fs::remove_file(rig.desk.dir.join("reads")).expect("reads back");
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    assert_eq!(held(&rig.desk.toasts).len(), 1);
}

/// A take whose reads fail once and then work raises no toast: a failed read
/// is tried again before the take is held back.
#[test]
fn a_take_whose_reads_fail_once_and_then_work_raises_no_toast() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    rig.desk.fail_reads_for(1);
    let session = rig.hold();
    session.show("fix it");
    assert!(
        held(&rig.desk.toasts).is_empty(),
        "{:?}",
        held(&rig.desk.toasts)
    );
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A final text for a pane that is gone is a failed delivery with the
/// closed-pane toast, and nothing is sent.
#[test]
fn a_final_text_for_a_gone_pane_fails_with_the_closed_pane_toast_and_sends_nothing() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "1");
    rig.desk.close_pane();
    let reply = rig.take();
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(why.contains("the pane is closed"), "{why}");
    assert!(why.contains("text: 1"), "{why}");
    assert!(held(&rig.desk.calls).is_empty(), "nothing sent");
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert!(
        toasts[0].starts_with("Dictation failed: w1:p1"),
        "{toasts:?}"
    );
    let lines = journalled(&rig.journal);
    assert!(
        lines
            .iter()
            .any(|line| line == "delivery failed: pane=w1:p1 reason=the pane is closed"),
        "{lines:?}"
    );
    assert_eq!(rig.parked(PANE), 0);
}

/// A second take in the same pane probes for itself and raises its own toast:
/// nothing of the first take carries over.
#[test]
fn a_second_take_in_the_same_pane_probes_for_itself_and_raises_its_own_toast() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.desk.hide_for(1_000_000);
    let session = rig.hold();
    session.show("fix it");
    assert_eq!(*held(&rig.desk.calls), vec!["•".to_string()]);
    assert_eq!(held(&rig.desk.toasts).len(), 1);
    rig.fail();
    say(&mut rig, "second take");
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    assert_eq!(
        *held(&rig.desk.calls),
        vec!["•".to_string(), "•".to_string()],
        "the second take probes for itself"
    );
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 2, "{toasts:?}");
}

/// A box that goes out of sight between the place check and the typing gets
/// nothing: the text parks, raises the take's toast, and goes in once the box
/// shows.
#[test]
fn a_box_that_goes_out_of_sight_before_the_typing_parks_the_text() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(60);
    say(&mut rig, "1");
    rig.desk.vanish_after(1);
    let reply = rig.take();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert!(
        held(&rig.desk.calls).is_empty(),
        "nothing sent while the box was hidden"
    );
    assert_eq!(rig.parked(PANE), 1);
    assert_eq!(held(&rig.desk.toasts).len(), 1);
    std::fs::remove_file(rig.desk.dir.join("reads")).expect("reads back");
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE 1 ");
    assert_eq!(rig.parked(PANE), 0);
}

/// A long text whose box goes out of sight behind its first piece is a failed
/// delivery: the rest is not sent, the journal and the toast say why, and the
/// reply carries the text.
#[test]
fn a_long_text_whose_box_vanishes_behind_a_piece_fails_without_the_rest() {
    let long = "word ".repeat(200);
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.show_max = Duration::from_millis(200);
    say(&mut rig, &long);
    let desk = Arc::clone(&rig.desk);
    rig.desk.policy(move |keys| {
        if keys.contains("word") {
            std::fs::write(desk.dir.join("reads"), "0").expect("reads fail from here");
        }
        Verdict::Take
    });
    let reply = rig.take();
    let Reply::Error(why) = reply else {
        panic!("{reply:?}")
    };
    assert!(
        why.contains("the pane stopped showing an input box"),
        "{why}"
    );
    assert!(why.contains("word"), "{why}");
    let calls = held(&rig.desk.calls).clone();
    assert_eq!(
        calls.iter().filter(|call| call.contains("word")).count(),
        1,
        "{calls:?}"
    );
    let lines = journalled(&rig.journal);
    assert!(
        lines.iter().any(|line| {
            line == "delivery failed: pane=w1:p1 reason=the pane stopped showing an input box"
        }),
        "{lines:?}"
    );
    let toasts = held(&rig.desk.toasts).clone();
    assert!(
        toasts
            .iter()
            .any(|toast| toast.starts_with("Delivery failed: w1:p1:")),
        "{toasts:?}"
    );
}

/// `cancel` does not log a parked text as dropped while its text is going
/// in: the text leaves the queue before the pane's lock is let go.
#[test]
fn cancel_does_not_drop_a_parked_text_that_is_already_being_typed() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "a parked text");
    rig.desk.hide_for(1_000_000);
    assert!(matches!(rig.dictate(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    rig.desk.settle();
    rig.desk.show_box();
    let (entered, was_entered) = mpsc::channel();
    let (released, wait_for_release) = mpsc::channel::<()>();
    rig.desk.policy(move |keys| {
        if keys.contains("a parked text") {
            entered.send(()).expect("entered");
            wait_for_release.recv().expect("released");
        }
        Verdict::Take
    });
    let recorder = silent_recorder();
    std::thread::scope(|scope| {
        let releasing = scope.spawn(|| rig.park());
        was_entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the release reached its text call");
        let cancelling = scope.spawn(|| answer(&request("cancel", b""), &recorder, &rig.runtime));
        // Let `cancel` reach the pane's lock and wait there.
        std::thread::sleep(Duration::from_millis(100));
        released.send(()).expect("release the text call");
        cancelling.join().expect("cancel");
        releasing.join().expect("release");
    });
    let lines = journalled(&rig.journal);
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("parked text dropped:")),
        "{lines:?}"
    );
    assert_eq!(rig.desk.text(), "NOTE a parked text ");
    assert_eq!(rig.parked(PANE), 0);
}

/// The parked-text waiter sleeps while nothing is parked and wakes for the
/// first parked text.
#[test]
fn the_parked_waiter_waits_until_the_first_text_is_parked() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    let parked = Arc::clone(&rig.runtime.parked);
    let (noticed, woken) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        parked.wait_until_parked();
        noticed.send(()).expect("noticed");
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        woken.try_recv().is_err(),
        "the waiter woke with nothing parked"
    );
    rig.desk.hide_for(1_000_000);
    say(&mut rig, "a parked text");
    assert!(matches!(rig.dictate(), Reply::Ok(_)));
    woken
        .recv_timeout(Duration::from_secs(5))
        .expect("the waiter wakes for the first parked text");
    waiter.join().expect("waiter");
}

/// A preview answer whose place check saw the box sends nothing once the box
/// is out of sight; the take's toast says so, and the next answer types once
/// the box is back.
#[test]
fn a_preview_answer_with_no_box_after_the_place_check_sends_nothing() {
    let rig = Rig::new("NOTE", 60, 20).claude();
    rig.desk.hide_after(1);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert!(
        held(&rig.desk.calls).is_empty(),
        "{:?}",
        held(&rig.desk.calls)
    );
    assert_eq!(rig.desk.text(), "NOTE");
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert!(toasts[0].contains(PANE), "{toasts:?}");
    rig.desk.show_box();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
}

/// A final text whose preview stands in the box, when the box leaves before
/// the erase, parks with its preview tracked and goes in once the box returns.
#[test]
fn a_final_text_whose_box_leaves_before_the_erase_parks_with_its_preview() {
    for failed_read in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20).claude();
        rig.runtime.preview_timing.box_max = Duration::from_millis(120);
        rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "NOTE fix it");
        if failed_read {
            rig.desk.vanish_after(1);
        } else {
            rig.desk.hide_after(1);
        }
        let reply = rig.finish();
        assert!(
            matches!(reply, Reply::Ok(_)),
            "failed_read={failed_read}: {reply:?}"
        );
        assert_eq!(rig.parked(PANE), 1, "failed_read={failed_read}");
        assert_eq!(rig.desk.text(), "NOTE fix it", "failed_read={failed_read}");
        if failed_read {
            std::fs::remove_file(rig.desk.dir.join("reads")).expect("reads back");
        } else {
            rig.desk.show_box();
        }
        rig.park_done();
        assert_eq!(
            rig.desk.text(),
            "NOTE the final words ",
            "failed_read={failed_read}"
        );
        assert_eq!(rig.parked(PANE), 0, "failed_read={failed_read}");
    }
}

/// A take whose first answer is silence does not lose sight of a preview kept
/// in a hidden box: its words replace it once the box is back.
#[test]
fn silence_at_a_takes_start_keeps_a_preview_in_a_hidden_box_tracked() {
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty()).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(60);
    rig.hold().show("fix it");
    rig.desk.settle();
    rig.desk.hide_for(1_000_000);
    assert!(matches!(rig.finish(), Reply::Ok(_)));
    let (cancel, recorder) = (request("cancel", b""), silent_recorder());
    drop(answer(&cancel, &recorder, &rig.runtime));
    let session = rig.hold();
    session.show("");
    session.show("new words");
    rig.desk.show_box();
    session.show("new words now");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE new words now");
    assert!(matches!(rig.finish(), Reply::Ok(_)));
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// A question dialog that closes right behind the probe leaves the first words
/// to the input box, where the final text replaces them.
#[test]
fn a_dialog_that_closes_behind_the_probe_leaves_one_preview_in_the_box() {
    let rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty()).claude();
    rig.desk.hide_field_for(1_000_000);
    let session = rig.hold();
    let desk = Arc::clone(&rig.desk);
    let mut open = true;
    rig.desk.policy(move |keys| {
        if open && keys == DEL.to_string() {
            open = false;
            desk.show_box();
            return Verdict::Ignore;
        }
        Verdict::Take
    });
    session.show("fix it");
    rig.desk.settle();
    session.show("fix it now");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it now");
    assert!(matches!(rig.finish(), Reply::Ok(_)));
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// A view that swallows the backspaces of `cancel` and closes again within its
/// wait leaves no rest of the preview.
#[test]
fn cancel_looks_again_when_the_box_left_behind_its_backspaces() {
    let mut rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty()).claude();
    rig.hold().show("fix it");
    rig.desk.settle();
    rig.desk.hide_for(1_000_000);
    assert!(matches!(rig.finish(), Reply::Ok(_)));
    rig.runtime.preview_timing.box_max = Duration::from_secs(20);
    rig.desk.show_box();
    let desk = Arc::clone(&rig.desk);
    let mut swallowed = false;
    rig.desk.policy(move |keys| {
        if !swallowed && keys.chars().count() > 1 && keys.chars().all(|key| key == DEL) {
            swallowed = true;
            desk.hide_for(4);
            return Verdict::Ignore;
        }
        Verdict::Take
    });
    let (cancel, recorder) = (request("cancel", b""), silent_recorder());
    drop(answer(&cancel, &recorder, &rig.runtime));
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE");
    let lines = journalled(&rig.journal);
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("preview not erased:")),
        "{lines:?}"
    );
}

/// Words whose accents are characters of their own go on being previewed when
/// one failed read hid the box as the preview began.
#[test]
fn a_preview_with_split_accents_begun_unseen_goes_on_once_the_box_shows() {
    let rig = Rig::with(Screen::new("", 60, 20), Timing::hasty());
    rig.desk.fail_reads_for(1);
    let session = rig.hold();
    session.show("e\u{301}te\u{301} so");
    rig.desk.settle();
    session.show("e\u{301}te\u{301} so now");
    rig.desk.settle();
    let shown = rig.desk.text();
    assert_eq!(
        crate::delivery::input_box::composed(&shown),
        "\u{e9}t\u{e9} so now"
    );
    assert!(matches!(rig.finish(), Reply::Ok(_)));
    assert_eq!(rig.desk.text(), "the final words ");
}

/// The rest of a preview whose end the person took out is found whole, with
/// split accents in the preview or without.
#[test]
fn a_shortened_preview_with_split_accents_is_found_whole() {
    use crate::delivery::input_box::{Around, InputBox};
    let screen = Screen::new("NOTE fix it now", 60, 20);
    let shown = InputBox::find(&screen.draw()).expect("a box");
    let around = Around {
        ahead: "NOTE".to_string(),
        behind: String::new(),
    };
    for preview in [" fix it now \u{e9}t\u{e9}", " fix it now e\u{301}te\u{301}"] {
        assert_eq!(
            shown.shortened(&around, preview, "").as_deref(),
            Some(" fix it now"),
            "{preview:?}"
        );
    }
}

/// Whichever read of a delivery is the last to show the box, the final text
/// stands there once in the end and the person's text is whole. Sixteen takes,
/// one after the other, need about 8 seconds.
#[test]
fn a_box_that_leaves_behind_any_read_of_a_delivery_costs_no_text() {
    let mut parked = 0;
    for reads in 1..=16 {
        let rig = Rig::with(Screen::new("NOTE", 60, 20), Timing::hasty()).claude();
        let session = rig.hold();
        session.show("fix it");
        rig.desk.settle();
        rig.desk.hide_after(reads);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{reads} reads: {reply:?}");
        parked += rig.parked(PANE);
        rig.desk.show_box();
        rig.park_done();
        assert_eq!(rig.desk.text(), "NOTE the final words ", "{reads} reads");
        assert_eq!(rig.parked(PANE), 0, "{reads} reads");
    }
    assert!((4..16).contains(&parked), "{parked} of 16 parked");
}

/// A parked text whose box leaves between the release's read and its erase
/// stays parked instead of failing.
#[test]
fn a_parked_text_whose_box_leaves_before_the_erase_stays_parked() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(150);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    // The release's own read shows the box; every read after it shows no box.
    rig.desk.hide_after(1);
    rig.park();
    assert_eq!(rig.parked(PANE), 1, "the text stays parked");
    assert_eq!(rig.desk.text(), "NOTE fix it");
    let lines = journalled(&rig.journal);
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("delivery failed:")),
        "{lines:?}"
    );
}

/// A probe whose marker the hidden screen swallowed sends no backspace: the
/// box that comes back keeps its text, and the parked text goes in behind it.
#[test]
fn a_probe_whose_marker_did_not_show_sends_no_backspace() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    say(&mut rig, "fix it");
    rig.desk.hide_on(PANE, 1_000_000, false);
    let count = rig.desk.dir.join("count");
    std::fs::write(&count, "0").expect("count");
    let dir = format!("{:?}", rig.desk.dir);
    let script = format!(
        "#!/bin/sh\nd={dir}\nprintf x >> \"$d/readlog\"\np=\"$3\"\ncase \"$p\" in {PANE}) sfx=;; *) sfx=\"-$p\";; esac\n\
         read -r n < \"$d/count\"\necho $((n + 1)) > \"$d/count\"\n\
         if [ \"$n\" -lt 1 ]; then exec cat \"$d/noinput$sfx\"; fi\n\
         exec cat \"$d/screen$sfx\"\n"
    );
    crate::script_fixture::write_executable(
        std::path::Path::new(&rig.runtime.herdr_binary),
        &script,
    );
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "NOTE");
    assert_eq!(
        *held(&rig.desk.calls),
        vec!["•".to_string()],
        "no backspace for a swallowed marker"
    );
    assert_eq!(held(&rig.desk.toasts).len(), 1);
    assert_eq!(rig.parked(PANE), 1);
    rig.desk.show_box();
    rig.park();
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it ");
}

/// A preview that went into a text field is forgotten when the box shows, at
/// the final text, at a parked release, and at a preview answer.
#[test]
fn a_preview_in_a_text_field_is_forgotten_when_the_box_shows() {
    let run = |before: &str, draft: Option<&str>, parked: bool| {
        let mut rig = Rig::new(before, 60, 20).claude();
        rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
        rig.desk.hide_field_for(1_000_000);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.settle();
        assert_eq!(rig.desk.field_text(PANE), "fix it");
        if parked {
            rig.desk.hide_on(PANE, 1_000_000, false);
            let reply = rig.finish();
            assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
            assert_eq!(rig.parked(PANE), 1);
            rig.desk.show_box();
            if let Some(word) = draft {
                rig.desk.press(word);
                rig.desk.settle();
                assert_eq!(rig.desk.text(), word);
            }
            rig.park();
            rig.desk.settle();
        } else {
            rig.desk.show_box();
            let reply = rig.finish();
            assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        }
        rig.desk.text()
    };
    assert_eq!(
        run("fix", None, false),
        "fix the final words ",
        "the box is visible at the end"
    );
    assert_eq!(
        run("fix", None, true),
        "fix the final words ",
        "parked while the box holds the draft"
    );
    assert_eq!(
        run("", Some("fix"), true),
        "fix the final words ",
        "the draft stands in the box before the release"
    );

    let mut rig = Rig::new("fix", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    rig.desk.hide_field_for(1_000_000);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "fix it");
    rig.desk.hide_for(1_000_000);
    rig.desk.settle();
    rig.desk.show_box();
    session.show("fix it now");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "fix fix it now");
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.desk.text(), "fix the final words ");

    let mut rig = Rig::new("fix it", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    rig.desk.hide_field_for(1_000_000);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "fix it");
    rig.desk.hide_for(1_000_000);
    rig.desk.settle();
    rig.desk.show_box();
    rig.cancel();
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "fix it", "cancel keeps the box's own copy");
}

/// `cancel` waits for the box to erase the preview of a dropped parked text
/// after a later take in the pane replaced its session.
#[test]
fn cancel_erases_a_dropped_parked_texts_preview_after_a_later_take() {
    for later_empty in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20).claude();
        rig.runtime.preview_timing.box_max = Duration::from_secs(20);
        rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "NOTE fix it");
        rig.desk.hide_for(1_000_000);
        let reply = rig.finish();
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert_eq!(rig.parked(PANE), 1);
        if later_empty {
            say(&mut rig, "");
            drop(rig.dictate());
        } else {
            let _next = rig.hold();
        }
        assert_eq!(rig.parked(PANE), 1);
        let recorder = silent_recorder();
        // One look at the hidden box is not the wait: it shows after five.
        rig.desk.hide_for(5);
        let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        assert_eq!(rig.parked(PANE), 0, "later_empty={later_empty}");
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "NOTE", "later_empty={later_empty}");
    }
}

/// `cancel` drops a parked text before it answers a toggle recording that is
/// opening or running, so no parked text goes in after the answer.
#[test]
fn cancel_drops_a_parked_text_before_it_answers_a_toggle_recording() {
    for opening in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20).claude();
        rig.runtime.ptt.toggle = true;
        say(&mut rig, "parked words");
        rig.desk.hide_for(1_000_000);
        assert!(matches!(rig.dictate(), Reply::Ok(_)), "opening={opening}");
        assert_eq!(rig.parked(PANE), 1, "opening={opening}");
        rig.desk.settle();
        let hold = crate::ptt::Hold {
            target: PANE.to_string(),
            cwd: None,
            agent: Some("claude".to_string()),
            tab: None,
            began: 0,
            last_poke: 0,
            pokes: 1,
            end_press: None,
            cancelled: false,
        };
        *held(&rig.runtime.hold) = if opening {
            crate::ptt::HoldState::Opening(hold)
        } else {
            crate::ptt::HoldState::Live(hold)
        };
        let recorder = silent_recorder();
        let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
        assert!(
            matches!(reply, Reply::Ok(_)),
            "opening={opening}: {reply:?}"
        );
        assert_eq!(
            rig.parked(PANE),
            0,
            "opening={opening}: cancel answers after the drop"
        );
        assert!(
            journalled(&rig.journal)
                .iter()
                .any(|line| line.starts_with("parked text dropped: pane=w1:p1")),
            "opening={opening}"
        );
        rig.desk.show_box();
        rig.park_done();
        assert_eq!(
            rig.desk.text(),
            "NOTE",
            "opening={opening}: the dropped text never goes in"
        );
    }
}

/// A take behind a parked text looks for its place first: it raises no toast
/// while the box shows, and its own when none shows.
#[test]
fn a_take_behind_a_parked_text_toasts_only_when_no_box_shows() {
    for visible in [true, false] {
        let mut rig = Rig::new("NOTE", 60, 20).claude();
        rig.desk.hide_for(1_000_000);
        say(&mut rig, "first take");
        assert!(matches!(rig.take(), Reply::Ok(_)));
        assert_eq!(rig.parked(PANE), 1);
        if visible {
            rig.desk.show_box();
        }
        say(&mut rig, "second take");
        let reply = rig.take();
        assert!(
            matches!(reply, Reply::Ok(_)),
            "visible={visible}: {reply:?}"
        );
        assert_eq!(rig.parked(PANE), 2, "visible={visible}");
        let toasts = held(&rig.desk.toasts).clone();
        assert_eq!(
            toasts.len(),
            if visible { 1 } else { 2 },
            "visible={visible}: {toasts:?}"
        );
        if visible {
            rig.park_done();
            assert_eq!(rig.desk.text(), "NOTE first take second take ");
            assert_eq!(rig.parked(PANE), 0);
        }
    }
}

/// Points the rig's herdr at a wrapper script: `guard` runs on every call
/// before the real script is exec'd, with the desk's directory in `$d`.
fn wrap_herdr(rig: &Rig, guard: &str) {
    let dir = rig.desk.dir.clone();
    let real = dir.join("herdr-real");
    std::fs::rename(&rig.runtime.herdr_binary, &real).expect("move herdr");
    let quoted = format!("{dir:?}");
    let script = format!("#!/bin/sh\nd={quoted}\n{guard}\nexec \"$d/herdr-real\" \"$@\"\n");
    crate::script_fixture::write_executable(
        std::path::Path::new(&rig.runtime.herdr_binary),
        &script,
    );
}

/// `cancel` drops a waiting text whose pane the release is reading: the
/// release holds the pane's lock while it reads, so `cancel` waits there and
/// drops the text before the box ever shows.
#[test]
fn cancel_drops_a_parked_text_whose_pane_is_being_read() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(120);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(5);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    std::fs::write(rig.desk.dir.join("block"), "1").expect("block");
    wrap_herdr(
        &rig,
        "touch \"$d/inread\"\n\
         i=0\n\
         while [ -f \"$d/block\" ] && [ \"$i\" -lt 3000 ]; do sleep 0.005; i=$((i + 1)); done",
    );
    let recorder = silent_recorder();
    let lines = journalled(&rig.journal).len();
    std::thread::scope(|scope| {
        let dir = &rig.desk.dir;
        let unblocker = scope.spawn(move || {
            while !dir.join("inread").exists() {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(100));
            std::fs::remove_file(dir.join("block")).expect("unblock");
        });
        let releasing = scope.spawn(|| rig.park());
        while !rig.desk.dir.join("inread").exists() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        releasing.join().expect("release");
        unblocker.join().expect("unblock");
    });
    assert_eq!(
        rig.parked(PANE),
        0,
        "cancel dropped the text whose pane was being read"
    );
    let added = journalled(&rig.journal)[lines..].to_vec();
    assert!(
        added
            .iter()
            .any(|line| line.starts_with("parked text dropped: pane=w1:p1")),
        "{added:?}"
    );
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(
        rig.desk.text(),
        "NOTE fix it",
        "the dropped text never goes in"
    );
}

/// A preview standing in the input box is still erased by `cancel` after a
/// take went into a question dialog: the dialog's text field does not make the
/// box's preview the field's.
#[test]
fn cancel_erases_a_box_preview_after_a_take_went_into_a_dialog() {
    for waiting in [false, true] {
        let mut rig = Rig::new("NOTE", 60, 20).claude();
        rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
        rig.runtime.preview_timing.box_max = Duration::from_millis(200);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "NOTE fix it");
        rig.desk.hide_field_for(1_000_000);
        if waiting {
            say(&mut rig, "first text");
            assert!(matches!(rig.finish(), Reply::Ok(_)));
            assert_eq!(rig.parked(PANE), 1);
        }
        say(&mut rig, "2");
        let reply = rig.take();
        assert!(
            matches!(reply, Reply::Ok(_)),
            "waiting={waiting}: {reply:?}"
        );
        rig.desk.settle();
        rig.desk.show_box();
        rig.desk.settle();
        let recorder = silent_recorder();
        let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
        assert!(
            matches!(reply, Reply::Ok(_)),
            "waiting={waiting}: {reply:?}"
        );
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "NOTE", "waiting={waiting}");
    }
}

/// A preview that went into a question dialog's text field is never erased
/// from the input box, even when the box later holds the same words: a take
/// into the box or `cancel` after a tap forgets it instead.
#[test]
fn a_field_preview_is_never_erased_from_an_input_box_holding_the_same_words() {
    for way in ["cancel after a tap", "dictate", "silence"] {
        let mut rig = Rig::new("", 60, 20).claude();
        rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
        rig.desk.hide_field_for(1_000_000);
        let session = rig.hold();
        session.show("fix it");
        rig.desk.settle();
        assert_eq!(rig.desk.field_text(PANE), "fix it");
        rig.desk.show_box();
        rig.desk.press("fix it");
        rig.desk.settle();
        assert_eq!(rig.desk.text(), "fix it", "{way}");
        if way == "dictate" {
            say(&mut rig, FINAL);
            let reply = rig.take();
            assert!(matches!(reply, Reply::Ok(_)), "{way}: {reply:?}");
            rig.desk.settle();
            assert_eq!(rig.desk.text(), "fix it the final words ", "{way}");
        } else if way == "silence" {
            say(&mut rig, "");
            let reply = rig.take();
            assert!(matches!(reply, Reply::Ok(_)), "{way}: {reply:?}");
            rig.desk.settle();
            assert_eq!(rig.desk.text(), "fix it", "{way}: kept the box's words");
        } else {
            let _tap = rig.hold();
            rig.cancel();
            rig.desk.settle();
            assert_eq!(rig.desk.text(), "fix it", "{way}: kept the box's words");
        }
    }
}

/// A take behind a waiting text that finds only a question dialog raises its
/// toast: its words do not go into that dialog.
#[test]
fn a_take_behind_a_parked_text_in_a_dialog_raises_its_toast() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    rig.desk.hide_for(1_000_000);
    say(&mut rig, "first take");
    assert!(matches!(rig.take(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    let toasts = held(&rig.desk.toasts).len();
    rig.desk.hide_field_for(1_000_000);
    say(&mut rig, "1");
    let reply = rig.take();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 2);
    rig.desk.settle();
    assert_eq!(
        rig.desk.field_text(PANE),
        "",
        "nothing goes into the dialog"
    );
    let now = held(&rig.desk.toasts).clone();
    assert_eq!(now.len(), toasts + 1, "{now:?}");
    assert!(
        now.last()
            .unwrap()
            .starts_with("Dictation still active: w1:p1"),
        "{now:?}"
    );
}

/// A question dialog's preview survives a pane read that fails for longer
/// than the probe's wait: the final text replaces the preview in the field
/// instead of going behind it.
#[test]
fn a_dialog_preview_survives_a_failed_read_and_the_final_text_replaces_it() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(100);
    rig.desk.hide_field_for(1_000_000);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "fix it");
    rig.desk.vanish_after(0);
    session.show("fix it now");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "fix it", "nothing sent blind");
    let lines = journalled(&rig.journal);
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("preview not erased:")),
        "{lines:?}"
    );
    std::fs::remove_file(rig.desk.dir.join("reads")).expect("reads back");
    rig.desk.settle();
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text(PANE), "the final words ");
}

/// A box that leaves right behind the final erase's backspaces keeps the
/// preview tracked while the text waits; once the box shows again, the
/// preview is erased and the text typed behind nothing.
#[test]
fn a_box_that_leaves_behind_the_final_erase_keeps_the_preview_tracked() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    let desk = Arc::clone(&rig.desk);
    rig.desk.policy(move |keys| {
        if keys.chars().count() > 1 && keys.chars().all(|c| c == DEL) {
            std::fs::write(desk.dir.join("noinput"), offscreen_draw()).expect("noinput");
            std::fs::write(desk.dir.join("hide"), "1000000").expect("hide");
        }
        Verdict::Take
    });
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1);
    assert!(
        preview_has_text(&rig.runtime, Some(PANE)),
        "the preview stays tracked while the text waits"
    );
    rig.desk.policy(|_| Verdict::Take);
    rig.desk.show_box();
    rig.park_done();
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE the final words ");
}

/// `cancel` looks at every pane whose preview waits for its box until the one
/// shared wait is up: a box that shows in the second pane while the first
/// stays hidden is still erased. The test waits out the shared bound, about
/// one and a half seconds.
#[test]
fn cancel_waits_for_every_hidden_box_together() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(1500);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(10);
    rig.desk.add_pane("w1:p2", Screen::new("TOP", 60, 20));
    let first = rig.hold();
    first.show("fix it");
    rig.desk.settle();
    rig.desk.hide_for(1_000_000);
    say(&mut rig, "first text");
    assert!(matches!(rig.take(), Reply::Ok(_)));
    let second = rig.hold_on("w1:p2");
    second.show("fix it");
    rig.desk.settle();
    rig.desk.hide_on("w1:p2", 1_000_000, false);
    say(&mut rig, "second text");
    assert!(matches!(rig.take_on("w1:p2"), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    assert_eq!(rig.parked("w1:p2"), 1);
    rig.desk.show_box_on("w1:p2");
    wrap_herdr(
        &rig,
        "if [ \"$3\" = \"w1:p2\" ]; then\n\
           if [ -f \"$d/p2show\" ]; then cat \"$d/screen-w1:p2\"; else cat \"$d/noinput-w1:p2\"; fi\n\
           exit 0\n\
         fi",
    );
    let recorder = silent_recorder();
    let before = rig.desk.reads();
    std::thread::scope(|scope| {
        let dir = rig.desk.dir.clone();
        let cancelling = scope.spawn(|| answer(&request("cancel", b""), &recorder, &rig.runtime));
        while rig.desk.reads() == before {
            std::thread::sleep(Duration::from_millis(1));
        }
        // The second pane's box shows while the first stays hidden, and hides
        // again before the first pane's own wait would have run out.
        std::fs::write(dir.join("p2show"), "1").expect("p2show");
        std::thread::sleep(Duration::from_millis(1000));
        std::fs::remove_file(dir.join("p2show")).expect("p2show gone");
        let (reply, _) = cancelling.join().expect("cancel");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    });
    rig.desk.settle();
    assert_eq!(
        rig.desk.text_of("w1:p2"),
        "TOP",
        "the box that showed during the wait was erased"
    );
    rig.desk.show_box();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    assert!(preview_has_text(&rig.runtime, Some(PANE)));
}

/// `cancel` asks whether a session is still its pane's newest before it
/// touches the pane: a newer hold's preview typed while `cancel` waits in
/// another pane stays tracked.
#[test]
fn cancel_leaves_a_newer_previews_tracking_after_an_older_dialog_take() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(300);
    rig.runtime.preview_timing.look_poll = Duration::from_millis(10);
    rig.desk.add_pane("w1:p2", Screen::new("BASE", 60, 20));
    let first = rig.hold();
    first.show("fix it");
    rig.desk.settle();
    rig.desk.hide_for(1_000_000);
    say(&mut rig, "first text");
    assert!(matches!(rig.take(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    rig.desk.hide_on("w1:p2", 1_000_000, true);
    let older = rig.hold_on("w1:p2");
    older.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.field_text("w1:p2"), "fix it");
    rig.desk.show_box_on("w1:p2");
    rig.desk.settle();
    let recorder = silent_recorder();
    let before = rig.desk.reads();
    std::thread::scope(|scope| {
        let cancelling = scope.spawn(|| answer(&request("cancel", b""), &recorder, &rig.runtime));
        while rig.desk.reads() == before {
            std::thread::sleep(Duration::from_millis(1));
        }
        let newer = rig.hold_on("w1:p2");
        newer.show("new words");
        rig.desk.settle();
        assert_eq!(rig.desk.text_of("w1:p2"), "BASE new words");
        let (reply, _) = cancelling.join().expect("cancel");
        assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
        newer.show("new words now");
        rig.desk.settle();
    });
    assert_eq!(
        rig.desk.text_of("w1:p2"),
        "BASE new words now",
        "the newer preview stays tracked"
    );
}

/// A closed pane raises no toast while the recording runs; the final text
/// says that the pane is closed.
#[test]
fn a_closed_pane_raises_no_toast_while_the_recording_runs() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.desk.close_pane();
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert!(
        held(&rig.desk.toasts).is_empty(),
        "{:?}",
        held(&rig.desk.toasts)
    );
    assert!(held(&rig.desk.calls).is_empty(), "{:?}", rig.desk.calls);
    say(&mut rig, "1");
    let reply = rig.take();
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    let toasts = held(&rig.desk.toasts).clone();
    assert_eq!(toasts.len(), 1, "{toasts:?}");
    assert!(
        toasts[0].starts_with("Dictation failed: w1:p1"),
        "{toasts:?}"
    );
}

/// Parking a text writes one journal line naming the pane and the recording.
#[test]
fn parked_text_writes_its_journal_line() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "a parked text");
    rig.desk.hide_for(1_000_000);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    let take = rig.desk.dir.join("take.wav");
    let expected = format!(
        "parked: pane=w1:p1 take={}; the text waits for the input box",
        take.display()
    );
    let lines = journalled(&rig.journal);
    assert!(lines.iter().any(|line| line == &expected), "{lines:?}");
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE a parked text ");
}

/// An empty preview answer while a text waits changes nothing: the waiting
/// preview stays tracked and `cancel` erases it once the box is back.
#[test]
fn an_empty_preview_answer_while_a_text_waits_changes_nothing() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(200);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    say(&mut rig, "parked words");
    assert!(matches!(rig.take(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    let next = rig.hold();
    next.show("");
    rig.desk.settle();
    assert_eq!(
        rig.desk.text(),
        "NOTE fix it",
        "the hidden box is unchanged"
    );
    assert!(
        preview_has_text(&rig.runtime, Some(PANE)),
        "the waiting preview stays tracked"
    );
    let lines = journalled(&rig.journal);
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("preview not erased:")),
        "{lines:?}"
    );
    rig.desk.show_box();
    let recorder = silent_recorder();
    let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE", "the dropped preview is erased");
}

/// No erase by count goes into a guarded pane: a preview typed unseen whose
/// final erase finds no box leaves the person's words alone and waits.
#[test]
fn a_final_erase_with_no_box_never_counts_backspaces_into_a_guarded_pane() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.probe_max = Duration::from_millis(200);
    wrap_herdr(
        &rig,
        "n=$(cat \"$d/failcount\" 2>/dev/null || echo 0)\nn=$((n + 1))\n\
         echo \"$n\" > \"$d/failcount\"\n\
         if [ \"$n\" -eq 2 ] || [ \"$n\" -eq 5 ]; then exit 1; fi",
    );
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTEfix it");
    rig.desk.press(" ok");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTEfix it ok");
    let calls = held(&rig.desk.calls).len();
    let reply = rig.finish();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1, "the text waits for the box");
    assert_eq!(rig.desk.text(), "NOTEfix it ok");
    let after = held(&rig.desk.calls)[calls..].to_vec();
    assert!(
        !after.iter().any(|call| call.contains(DEL)),
        "no backspace by count went into the guarded pane: {after:?}"
    );
}

/// The daemon's own loop types a waiting text once its box shows: `serve`
/// starts the thread that looks after waiting texts.
#[test]
fn serve_types_a_waiting_text_once_the_box_shows() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "a parked text");
    rig.desk.hide_for(1_000_000);
    assert!(matches!(rig.dictate(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    rig.desk.show_box();
    let Rig { runtime, desk, .. } = rig;
    let address = crate::transport::tests_support::probe_address("serve-parked-text");
    let stop_address = address.clone();
    let listener = crate::transport::listen(&address).expect("listen");
    let served = std::thread::spawn(move || {
        serve(
            listener,
            address,
            Arc::new(silent_recorder()),
            Arc::new(runtime),
        )
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while desk.text() != "NOTE a parked text " {
        assert!(
            std::time::Instant::now() < deadline,
            "the served daemon typed nothing: {:?}",
            desk.text()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut client =
        std::io::BufReader::new(crate::transport::connect(&stop_address).expect("connect"));
    Request {
        command: "stop".into(),
        entrypoint: None,
        context: vec![],
    }
    .write_to(client.get_mut())
    .expect("write");
    assert!(matches!(
        Reply::read_from(&mut client).expect("reply"),
        Reply::Ok(_)
    ));
    served.join().expect("serve ends");
}

/// A waiting text keeps its recording until it is typed.
#[test]
fn a_waiting_text_keeps_its_recording_until_it_is_typed() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    say(&mut rig, "a parked text");
    rig.desk.hide_for(1_000_000);
    let reply = rig.dictate();
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    let take = rig.desk.dir.join("take.wav");
    assert_eq!(rig.parked(PANE), 1);
    assert!(take.exists(), "the recording is kept while the text waits");
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE a parked text ");
    assert_eq!(rig.parked(PANE), 0);
    assert!(!take.exists(), "the recording goes once the text is in");
}

/// A refused `cancel` drops no waiting text: a toggle recording already in
/// its pipeline refuses it, and the text still goes in once the box shows.
#[test]
fn a_refused_cancel_drops_no_parked_text() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.ptt.toggle = true;
    say(&mut rig, "parked words");
    rig.desk.hide_for(1_000_000);
    assert!(matches!(rig.dictate(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    let hold = crate::ptt::Hold {
        target: PANE.to_string(),
        cwd: None,
        agent: Some("claude".to_string()),
        tab: None,
        began: 0,
        last_poke: 0,
        pokes: 1,
        end_press: None,
        cancelled: false,
    };
    *held(&rig.runtime.hold) = crate::ptt::HoldState::Ending(hold);
    let recorder = silent_recorder();
    let lines = journalled(&rig.journal).len();
    let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 1, "a refused cancel drops nothing");
    let added = journalled(&rig.journal)[lines..].to_vec();
    assert!(
        !added
            .iter()
            .any(|line| line.starts_with("parked text dropped:")),
        "{added:?}"
    );
    *held(&rig.runtime.hold) = crate::ptt::HoldState::Idle;
    rig.desk.show_box();
    rig.park_done();
    assert_eq!(rig.desk.text(), "NOTE parked words ");
    assert_eq!(rig.parked(PANE), 0);
}

/// `cancel` sends no backspace into a screen that stops showing its box right
/// after the erase's look: the tracked preview waits for the box.
#[test]
fn cancel_sends_no_backspace_into_a_hidden_screen() {
    let mut rig = Rig::new("NOTE", 60, 20).claude();
    rig.runtime.preview_timing.box_max = Duration::from_millis(200);
    let session = rig.hold();
    session.show("fix it");
    rig.desk.settle();
    assert_eq!(rig.desk.text(), "NOTE fix it");
    rig.desk.hide_for(1_000_000);
    assert!(matches!(rig.finish(), Reply::Ok(_)));
    assert_eq!(rig.parked(PANE), 1);
    rig.desk.show_box();
    let dir = rig.desk.dir.clone();
    let real = dir.join("herdr-real");
    std::fs::rename(&rig.runtime.herdr_binary, &real).expect("move herdr");
    std::fs::write(dir.join("noinput"), offscreen_draw()).expect("noinput");
    let marker = '\u{b7}';
    let quoted = format!("{dir:?}");
    let script = format!(
        "#!/bin/sh\nd={quoted}\n\
         \"$d/herdr-real\" \"$@\" > \"$d/out\"\n\
         st=$?\n\
         if [ -f \"$d/arm\" ] && grep -q '{marker}' \"$d/out\"; then\n\
           if [ -f \"$d/seen\" ]; then\n\
             echo 1000000 > \"$d/hide\"\n\
             cat \"$d/noinput\"\n\
             exit 0\n\
           fi\n\
           : > \"$d/seen\"\n\
         fi\n\
         cat \"$d/out\"\n\
         exit $st\n"
    );
    crate::script_fixture::write_executable(
        std::path::Path::new(&rig.runtime.herdr_binary),
        &script,
    );
    std::fs::write(dir.join("arm"), "1").expect("arm");
    let calls = held(&rig.desk.calls).len();
    let recorder = silent_recorder();
    let (reply, _) = answer(&request("cancel", b""), &recorder, &rig.runtime);
    assert!(matches!(reply, Reply::Ok(_)), "{reply:?}");
    assert_eq!(rig.parked(PANE), 0);
    let after = held(&rig.desk.calls)[calls..].to_vec();
    assert!(
        !after.iter().any(|call| call.contains(DEL)),
        "cancel sent a backspace into a hidden screen: {after:?}"
    );
    rig.desk.show_box();
    assert_eq!(rig.desk.text(), "NOTE fix it\u{b7}");
    assert!(preview_has_text(&rig.runtime, Some(PANE)));
}
