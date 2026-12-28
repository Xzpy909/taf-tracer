//! Divides the work on a block of the strong method, so that several processors can do it.
//!
//! The data is cut into parts, and each part goes through three steps:
//!
//! 1. Finding matches. This needs the search to be done with the parts before it, but several
//!    threads can search one part together.
//! 2. Parsing, which chooses between the matches. It needs to know what is likely, and for that it
//!    gets the model from a few parts before. So several parts can be parsed at the same time.
//! 3. Coding, one part after the other.
//!
//! Which model a part gets depends only on its number. So the result is the same with any number
//! of processors, and whatever is done first.

use super::finder::{Effort, Finder, Search};
use super::strong::{Packer, Parser, Start, Step};
use super::window::Window;
use crate::helpers::Helpers;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, Scope};

/// How large the parts are.
pub(crate) const PART: usize = 1 << 17;
/// The most parts between the model that a part gets and the part itself.
const LAG: usize = 8;
/// How many parts can have their matches before they can be parsed.
const FOUND_EARLY: usize = 2;

/// How many parts have to be coded before this one is parsed. At the start, when the model still
/// changes a lot, it has to be a newer one.
fn needed(part: usize) -> usize {
    part - LAG.min(part / 2)
}

enum Task {
    Code(Box<Packer>, Vec<Step>),
    Parse(usize, Window, Arc<Start>),
    /// Starts the search in a part.
    Prepare(usize),
    /// Takes part in a search that was started.
    Search(Arc<Search>),
}

struct State {
    /// How many parts were coded, and what is needed for the next one, unless a thread has it.
    coded: usize,
    packer: Option<Box<Packer>>,
    /// The models for the next parts, by how many parts were coded before.
    starts: BTreeMap<usize, Arc<Start>>,
    /// What was found, for the parts from `parsed` on.
    found: VecDeque<Window>,
    /// How many parts were given to a parser.
    parsed: usize,
    /// The results of the parsers.
    steps: BTreeMap<usize, Vec<Step>>,
    /// How many parts were given to the search, and the one that is running.
    searched: usize,
    is_preparing: bool,
    search: Option<Arc<Search>>,
    /// Used again, so that there is less memory to ask for.
    windows: Vec<Window>,
    parsers: Vec<Box<Parser>>,
    lists: Vec<Vec<Step>>,
    /// Whether a thread panicked.
    is_broken: bool,
}

struct Pipeline<'a> {
    data: &'a [u8],
    effort: Effort,
    count: usize,
    finder: Finder<'a>,
    helpers: &'a Helpers,
    state: Mutex<State>,
    /// Something was done, so there may be a new task.
    changed: Condvar,
}

/// Makes sure that nobody waits for a thread that panicked.
struct Watch<'p, 'a>(&'p Pipeline<'a>);

impl Drop for Watch<'_, '_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.state().is_broken = true;
            self.0.changed.notify_all();
        }
    }
}

pub(crate) fn pack(data: &[u8], effort: Effort, packer: Packer, helpers: &Helpers) -> Vec<u8> {
    let state = State {
        coded: 0,
        starts: BTreeMap::from([(0, Arc::new(packer.start()))]),
        packer: Some(Box::new(packer)),
        found: VecDeque::new(),
        parsed: 0,
        steps: BTreeMap::new(),
        searched: 0,
        is_preparing: false,
        search: None,
        windows: Vec::new(),
        parsers: Vec::new(),
        lists: Vec::new(),
        is_broken: false,
    };
    let pipeline = Pipeline {
        data,
        effort,
        count: data.len().div_ceil(PART),
        finder: Finder::new(data, effort),
        helpers,
        state: Mutex::new(state),
        changed: Condvar::new(),
    };
    thread::scope(|scope| pipeline.work(scope, true));
    let state = pipeline.state.into_inner();
    let packer = state.unwrap_or_else(|e| e.into_inner()).packer;
    packer.expect("all parts are done").finish(data)
}

impl State {
    /// Takes the most urgent thing that can be done now.
    fn next_task(&mut self, count: usize) -> Option<Task> {
        if self.packer.is_some()
            && let Some(steps) = self.steps.remove(&self.coded)
        {
            return self.packer.take().map(|p| Task::Code(p, steps));
        }
        if !self.found.is_empty() && needed(self.parsed) <= self.coded {
            let part = self.parsed;
            self.parsed += 1;
            // Later parts never need an older one.
            self.starts = self.starts.split_off(&needed(part));
            let start = self.starts[&needed(part)].clone();
            return self.found.pop_front().map(|w| Task::Parse(part, w, start));
        }
        if let Some(search) = self.search.as_ref().filter(|s| s.has_more()) {
            return Some(Task::Search(search.clone()));
        }
        if self.search.is_none()
            && !self.is_preparing
            && self.searched < count
            && needed(self.searched) <= self.coded + FOUND_EARLY
        {
            self.is_preparing = true;
            self.searched += 1;
            return Some(Task::Prepare(self.searched - 1));
        }
        None
    }

    fn has_task(&self, count: usize) -> bool {
        (self.packer.is_some() && self.steps.contains_key(&self.coded))
            || (!self.found.is_empty() && needed(self.parsed) <= self.coded)
            || self.search.as_ref().is_some_and(|s| s.has_more())
            || (self.search.is_none()
                && !self.is_preparing
                && self.searched < count
                && needed(self.searched) <= self.coded + FOUND_EARLY)
    }
}

impl<'a> Pipeline<'a> {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn part(&self, number: usize) -> Range<usize> {
        number * PART..self.data.len().min((number + 1) * PART)
    }

    /// Does what there is to do. The first thread stays until the end, and the others only while
    /// they are of use here and not needed for something else.
    fn work<'s>(&'s self, scope: &'s Scope<'s, '_>, is_first: bool) {
        let _watch = Watch(self);
        let mut state = self.state();
        while state.coded < self.count {
            assert!(!state.is_broken, "another thread panicked");
            if !is_first && self.helpers.are_short() {
                // The first thread may be the only one left for the next task.
                self.changed.notify_all();
                return;
            }
            let Some(task) = state.next_task(self.count) else {
                if !is_first {
                    return;
                }
                state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let has_more = state.has_task(self.count);
            drop(state);
            if has_more {
                self.changed.notify_all();
                self.call_helper(scope);
            }
            self.run(task, scope);
            self.changed.notify_all();
            state = self.state();
        }
    }

    fn call_helper<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        if let Some(helper) = self.helpers.take() {
            let job = move || {
                let _helper = helper;
                self.work(scope, false);
            };
            // If there cannot be more threads, the others do the work.
            let _ = thread::Builder::new().spawn_scoped(scope, job);
        }
    }

    fn run<'s>(&'s self, task: Task, scope: &'s Scope<'s, '_>) {
        match task {
            Task::Code(mut packer, mut steps) => {
                packer.add(self.data, &steps);
                steps.clear();
                let start = Arc::new(packer.start());
                let mut state = self.state();
                state.coded += 1;
                let coded = state.coded;
                state.starts.insert(coded, start);
                state.packer = Some(packer);
                state.lists.push(steps);
            }
            Task::Parse(part, mut window, start) => {
                let mut state = self.state();
                let parser = state.parsers.pop();
                let mut steps = state.lists.pop().unwrap_or_default();
                drop(state);
                let mut parser =
                    parser.unwrap_or_else(|| Box::new(Parser::new(self.effort, &start)));
                let range = self.part(part);
                let data = &self.data[..range.end];
                parser.parse_part(data, range.start, &start, &mut window, &mut steps);
                let mut state = self.state();
                state.steps.insert(part, steps);
                state.parsers.push(parser);
                state.windows.push(window);
            }
            Task::Prepare(part) => {
                let window = self.state().windows.pop();
                let window = window.unwrap_or_else(Window::new);
                let search = Arc::new(self.finder.prepare(self.part(part), window));
                let mut state = self.state();
                state.is_preparing = false;
                state.search = Some(search.clone());
                drop(state);
                if search.has_more() {
                    self.changed.notify_all();
                    self.call_helper(scope);
                }
                self.search(search);
            }
            Task::Search(search) => self.search(search),
        }
    }

    fn search(&self, search: Arc<Search>) {
        self.finder.search(&search);
        let mut state = self.state();
        drop(search);
        // The last one that is done takes it away. A new one can only come after that.
        if let Some(search) = state.search.take() {
            match Arc::try_unwrap(search) {
                Ok(search) => state.found.push_back(self.finder.finish(search)),
                Err(search) => state.search = Some(search),
            }
        }
    }
}
