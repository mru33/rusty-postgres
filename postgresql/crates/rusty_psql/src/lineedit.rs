//! A small Emacs-style line editor.
//!
//! [`LineEditor`] is pure: it consumes [`Key`] events and returns an
//! [`EditorResult`] with an [`Action`] and the rendered display. Terminal I/O
//! lives behind [`crate::terminal::Terminal`], so the editor is fully testable
//! without a TTY.
//!
//! Supported bindings include cursor and word movement, kill/yank, transpose,
//! undo, history navigation, incremental reverse search, and multi-line
//! continuation while a SQL statement is incomplete.

use crate::split::StatementSplitter;

/// One decoded key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A printable character.
    Char(char),
    /// Return.
    Enter,
    /// Backspace.
    Backspace,
    /// Delete (forward).
    Delete,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Control plus a letter.
    Ctrl(char),
    /// Tab.
    Tab,
    /// Escape, also the prefix of Alt-key sequences.
    Escape,
}

/// What the caller should do after a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Keep reading keys.
    Continue,
    /// A complete line (or statement) was entered.
    Submit(String),
    /// Ctrl-C was pressed.
    Interrupt,
    /// Ctrl-D was pressed on an empty line.
    Eof,
    /// Keep reading and redraw; used after Tab and search changes.
    Redraw,
}

/// The result of feeding one key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorResult {
    /// What the caller should do.
    pub action: Action,
    /// The rendered editor contents (without terminal escape sequences).
    pub display: String,
}

/// A pending Tab-completion request.
///
/// The caller obtains one with [`LineEditor::take_completion_request`],
/// computes candidates (for example from SQL keywords or the catalog), and
/// passes them to [`LineEditor::apply_completions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionRequest {
    /// Byte offset where the completed word starts.
    pub start: usize,
    /// Byte offset where the completed word ends.
    pub end: usize,
    /// Text between `start` and the cursor.
    pub prefix: String,
    /// The whole buffer at the time Tab was pressed.
    pub line: String,
}

#[derive(Clone, Debug)]
struct Snapshot {
    buffer: String,
    cursor: usize,
}

#[derive(Clone, Debug)]
struct SearchState {
    query: String,
    index: Option<usize>,
    matched: Option<String>,
    original: String,
    original_cursor: usize,
}

/// An Emacs-style line editor.
#[derive(Debug)]
pub struct LineEditor {
    prompt: String,
    continuation_prompt: String,
    buffer: String,
    cursor: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    saved_current: String,
    kill_ring: String,
    undo: Vec<Snapshot>,
    escape_pending: bool,
    search: Option<SearchState>,
    completion_request: Option<CompletionRequest>,
    last_candidates: Vec<String>,
    single_line: bool,
}

impl LineEditor {
    /// Creates an editor with the given history (oldest first).
    #[must_use]
    pub fn new(history: Vec<String>) -> Self {
        Self {
            prompt: "=> ".to_owned(),
            continuation_prompt: "-> ".to_owned(),
            buffer: String::new(),
            cursor: 0,
            history,
            history_index: None,
            saved_current: String::new(),
            kill_ring: String::new(),
            undo: Vec::new(),
            escape_pending: false,
            search: None,
            completion_request: None,
            last_candidates: Vec::new(),
            single_line: false,
        }
    }

    /// When enabled, Enter always submits instead of continuing incomplete SQL.
    pub fn set_single_line(&mut self, single_line: bool) {
        self.single_line = single_line;
    }

    /// Sets the first-line prompt.
    pub fn set_prompt(&mut self, prompt: impl Into<String>) {
        self.prompt = prompt.into();
    }

    /// Sets the prompt used for continuation lines.
    pub fn set_continuation_prompt(&mut self, prompt: impl Into<String>) {
        self.continuation_prompt = prompt.into();
    }

    /// The current buffer.
    #[must_use]
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// The cursor as a byte offset into the buffer (always a char boundary).
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The history, oldest first.
    #[must_use]
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Replaces the history (for example after syncing with the session).
    pub fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
        self.history_index = None;
        self.saved_current.clear();
    }

    /// Candidates offered by the most recent Tab.
    #[must_use]
    pub fn last_candidates(&self) -> &[String] {
        &self.last_candidates
    }

    /// Replaces the buffer, for example with a pending SQL statement.
    pub fn set_buffer(&mut self, text: impl Into<String>) {
        self.buffer = text.into();
        self.cursor = self.buffer.len();
        self.history_index = None;
        self.saved_current.clear();
        self.undo.clear();
        self.search = None;
        self.escape_pending = false;
    }

    /// Clears the buffer and all transient editing state.
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
        self.history_index = None;
        self.saved_current.clear();
        self.undo.clear();
        self.search = None;
        self.escape_pending = false;
        self.completion_request = None;
    }

    /// The cursor's zero-based display line and column, accounting for prompts.
    #[must_use]
    pub fn cursor_position(&self) -> (usize, usize) {
        if self.search.is_some() {
            return (0, self.display().chars().count());
        }
        let before = &self.buffer[..self.cursor];
        let lines: Vec<&str> = before.split('\n').collect();
        let line = lines.len() - 1;
        let mut column = 0;
        for (index, text) in lines.iter().enumerate() {
            column = if index == 0 {
                self.prompt.chars().count()
            } else {
                self.continuation_prompt.chars().count()
            };
            column += text.chars().count();
        }
        (line, column)
    }

    /// A terminal escape sequence that redraws the display and repositions the
    /// cursor.
    #[must_use]
    pub fn ansi_redraw(&self) -> String {
        let display = self.display();
        let (cursor_line, cursor_column) = self.cursor_position();
        let total_lines = display.split('\n').count();
        let up = total_lines.saturating_sub(1).saturating_sub(cursor_line);
        let mut out = String::from("\r\x1b[K");
        out.push_str(&display);
        if up > 0 {
            out.push_str(&format!("\x1b[{up}A"));
        }
        out.push('\r');
        if cursor_column > 0 {
            out.push_str(&format!("\x1b[{cursor_column}C"));
        }
        out
    }

    /// Renders the buffer with prompts, or the reverse-search prompt.
    #[must_use]
    pub fn display(&self) -> String {
        if let Some(search) = &self.search {
            return format!(
                "(reverse-i-search)`{}': {}",
                search.query,
                search.matched.as_deref().unwrap_or("")
            );
        }
        let mut out = String::new();
        for (index, line) in self.buffer.split('\n').enumerate() {
            if index == 0 {
                out.push_str(&self.prompt);
            } else {
                out.push_str(&self.continuation_prompt);
            }
            out.push_str(line);
            if index + 1 < self.buffer.split('\n').count() {
                out.push('\n');
            }
        }
        out
    }

    /// Takes the pending completion request, if Tab was pressed.
    pub fn take_completion_request(&mut self) -> Option<CompletionRequest> {
        self.completion_request.take()
    }

    /// Borrows the pending completion request without consuming it.
    #[must_use]
    pub fn completion_request(&self) -> Option<&CompletionRequest> {
        self.completion_request.as_ref()
    }

    /// Applies completion candidates to the word recorded in the last request.
    pub fn apply_completions(&mut self, candidates: &[String]) {
        self.last_candidates = candidates.to_vec();
        let Some(request) = self.completion_request.take() else {
            return;
        };
        if candidates.is_empty() {
            return;
        }
        let replacement = if candidates.len() == 1 {
            candidates[0].clone()
        } else {
            common_prefix(candidates)
        };
        if replacement.is_empty() || replacement == request.prefix {
            return;
        }
        self.push_undo();
        self.buffer
            .replace_range(request.start..request.end, &replacement);
        self.cursor = request.start + replacement.len();
    }

    /// Feeds one key and returns the resulting action and display.
    pub fn feed(&mut self, key: Key) -> EditorResult {
        let action = self.handle(key);
        EditorResult {
            action,
            display: self.display(),
        }
    }

    fn handle(&mut self, key: Key) -> Action {
        if self.search.is_some() {
            return self.handle_search(key);
        }
        if self.escape_pending {
            self.escape_pending = false;
            match key {
                Key::Char('b') => {
                    self.word_left();
                    return Action::Continue;
                }
                Key::Char('f') => {
                    self.word_right();
                    return Action::Continue;
                }
                Key::Char('d') => {
                    self.kill_word_forward();
                    return Action::Continue;
                }
                Key::Char('t') => {
                    self.transpose();
                    return Action::Continue;
                }
                Key::Escape => return Action::Continue,
                _ => {}
            }
        }
        match key {
            Key::Char(ch) => {
                self.insert_char(ch);
                Action::Continue
            }
            Key::Enter => self.enter(),
            Key::Backspace => {
                self.backspace();
                Action::Continue
            }
            Key::Delete => {
                self.delete();
                Action::Continue
            }
            Key::Left => {
                self.move_left();
                Action::Continue
            }
            Key::Right => {
                self.move_right();
                Action::Continue
            }
            Key::Home => {
                self.cursor = 0;
                Action::Continue
            }
            Key::End => {
                self.cursor = self.buffer.len();
                Action::Continue
            }
            Key::Up => {
                self.history_up();
                Action::Continue
            }
            Key::Down => {
                self.history_down();
                Action::Continue
            }
            Key::Ctrl('a') => {
                self.cursor = 0;
                Action::Continue
            }
            Key::Ctrl('b') => {
                self.move_left();
                Action::Continue
            }
            Key::Ctrl('c') => {
                self.clear();
                Action::Interrupt
            }
            Key::Ctrl('d') => {
                if self.buffer.is_empty() {
                    Action::Eof
                } else {
                    self.delete();
                    Action::Continue
                }
            }
            Key::Ctrl('e') => {
                self.cursor = self.buffer.len();
                Action::Continue
            }
            Key::Ctrl('f') => {
                self.move_right();
                Action::Continue
            }
            Key::Ctrl('h') => {
                self.backspace();
                Action::Continue
            }
            Key::Ctrl('j') | Key::Ctrl('m') => self.enter(),
            Key::Ctrl('k') => {
                self.kill_to_end();
                Action::Continue
            }
            Key::Ctrl('l') => Action::Redraw,
            Key::Ctrl('n') => {
                self.history_down();
                Action::Continue
            }
            Key::Ctrl('p') => {
                self.history_up();
                Action::Continue
            }
            Key::Ctrl('r') => {
                self.start_search();
                Action::Redraw
            }
            Key::Ctrl('t') => {
                self.transpose();
                Action::Continue
            }
            Key::Ctrl('u') => {
                self.kill_to_start();
                Action::Continue
            }
            Key::Ctrl('w') => {
                self.kill_word_back();
                Action::Continue
            }
            Key::Ctrl('y') => {
                self.yank();
                Action::Continue
            }
            Key::Ctrl('_') => {
                self.undo();
                Action::Continue
            }
            Key::Tab => {
                self.begin_completion();
                Action::Redraw
            }
            Key::Escape => {
                self.escape_pending = true;
                Action::Continue
            }
            Key::Ctrl(_) => Action::Continue,
        }
    }

    fn handle_search(&mut self, key: Key) -> Action {
        match key {
            Key::Char(ch) => {
                if let Some(search) = &mut self.search {
                    search.query.push(ch);
                    search.index = Some(self.history.len());
                }
                self.repeat_search();
                Action::Redraw
            }
            Key::Backspace => {
                if let Some(search) = &mut self.search {
                    search.query.pop();
                    search.index = Some(self.history.len());
                }
                self.repeat_search();
                Action::Redraw
            }
            Key::Ctrl('r') => {
                self.repeat_search();
                Action::Redraw
            }
            Key::Enter => {
                self.accept_search();
                self.enter()
            }
            Key::Escape | Key::Ctrl('g') => {
                self.cancel_search();
                Action::Continue
            }
            Key::Ctrl('c') => {
                self.cancel_search();
                self.clear();
                Action::Interrupt
            }
            Key::Left | Key::Right | Key::Home | Key::End => {
                self.accept_search();
                self.handle(key)
            }
            _ => Action::Redraw,
        }
    }

    fn enter(&mut self) -> Action {
        if self.should_continue() {
            self.push_undo();
            self.buffer.insert(self.cursor, '\n');
            self.cursor += 1;
            return Action::Continue;
        }
        let line = self.buffer.clone();
        self.remember_history(&line);
        let submitted = line.clone();
        self.buffer.clear();
        self.cursor = 0;
        self.history_index = None;
        self.saved_current.clear();
        self.undo.clear();
        self.search = None;
        self.escape_pending = false;
        Action::Submit(submitted)
    }

    fn should_continue(&self) -> bool {
        if self.single_line {
            return false;
        }
        if self.buffer.trim().is_empty() {
            return false;
        }
        if self
            .buffer
            .lines()
            .any(|line| line.trim_start().starts_with('\\'))
        {
            return false;
        }
        let mut splitter = StatementSplitter::new();
        let _ = splitter.feed(&self.buffer);
        splitter.finish().is_some()
    }

    fn remember_history(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(line) {
            self.history.push(line.to_owned());
        }
    }

    fn insert_char(&mut self, ch: char) {
        self.push_undo();
        self.buffer.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = self.previous_boundary(self.cursor);
        self.push_undo();
        self.buffer.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    fn delete(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        let end = self.next_boundary(self.cursor);
        self.push_undo();
        self.buffer.replace_range(self.cursor..end, "");
    }

    fn move_left(&mut self) {
        self.cursor = self.previous_boundary(self.cursor);
    }

    fn move_right(&mut self) {
        self.cursor = self.next_boundary(self.cursor);
    }

    fn previous_boundary(&self, index: usize) -> usize {
        self.buffer[..index]
            .chars()
            .next_back()
            .map(|ch| index - ch.len_utf8())
            .unwrap_or(0)
    }

    fn next_boundary(&self, index: usize) -> usize {
        self.buffer[index..]
            .chars()
            .next()
            .map(|ch| index + ch.len_utf8())
            .unwrap_or(index)
    }

    fn word_left(&mut self) {
        let mut index = self.cursor;
        while index > 0 {
            let previous = self.previous_boundary(index);
            if !self.buffer[previous..index]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                break;
            }
            index = previous;
        }
        while index > 0 {
            let previous = self.previous_boundary(index);
            if self.buffer[previous..index]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                break;
            }
            index = previous;
        }
        self.cursor = index;
    }

    fn word_right(&mut self) {
        let mut index = self.cursor;
        while index < self.buffer.len() {
            let next = self.next_boundary(index);
            if !self.buffer[index..next]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                break;
            }
            index = next;
        }
        while index < self.buffer.len() {
            let next = self.next_boundary(index);
            if self.buffer[index..next]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                break;
            }
            index = next;
        }
        self.cursor = index;
    }

    fn kill_to_end(&mut self) {
        if self.cursor >= self.buffer.len() {
            return;
        }
        self.push_undo();
        self.kill_ring = self.buffer[self.cursor..].to_owned();
        self.buffer.truncate(self.cursor);
    }

    fn kill_to_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        self.kill_ring = self.buffer[..self.cursor].to_owned();
        self.buffer.replace_range(..self.cursor, "");
        self.cursor = 0;
    }

    fn kill_word_back(&mut self) {
        let mut start = self.cursor;
        while start > 0 {
            let previous = self.previous_boundary(start);
            if !self.buffer[previous..start]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                break;
            }
            start = previous;
        }
        while start > 0 {
            let previous = self.previous_boundary(start);
            if self.buffer[previous..start]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                break;
            }
            start = previous;
        }
        if start < self.cursor {
            self.push_undo();
            self.kill_ring = self.buffer[start..self.cursor].to_owned();
            self.buffer.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
    }

    fn kill_word_forward(&mut self) {
        let before = self.cursor;
        self.word_right();
        let end = self.cursor;
        self.cursor = before;
        if end > before {
            self.push_undo();
            self.kill_ring = self.buffer[before..end].to_owned();
            self.buffer.replace_range(before..end, "");
        }
    }

    fn yank(&mut self) {
        if self.kill_ring.is_empty() {
            return;
        }
        self.push_undo();
        let text = self.kill_ring.clone();
        self.buffer.insert_str(self.cursor, &text);
        self.cursor += text.len();
    }

    fn transpose(&mut self) {
        if self.buffer.chars().count() < 2 || self.cursor == 0 {
            return;
        }
        let left_start = self.previous_boundary(self.cursor);
        if self.cursor == self.buffer.len() {
            let right_start = self.previous_boundary(left_start);
            if right_start == left_start {
                return;
            }
            self.push_undo();
            let left = self.buffer[right_start..left_start].to_owned();
            let right = self.buffer[left_start..self.cursor].to_owned();
            self.buffer
                .replace_range(right_start..self.cursor, &format!("{right}{left}"));
        } else {
            let right_end = self.next_boundary(self.cursor);
            self.push_undo();
            let left = self.buffer[left_start..self.cursor].to_owned();
            let right = self.buffer[self.cursor..right_end].to_owned();
            self.buffer
                .replace_range(left_start..right_end, &format!("{right}{left}"));
            self.cursor = right_end;
        }
    }

    fn push_undo(&mut self) {
        self.undo.push(Snapshot {
            buffer: self.buffer.clone(),
            cursor: self.cursor,
        });
    }

    fn undo(&mut self) {
        if let Some(snapshot) = self.undo.pop() {
            self.buffer = snapshot.buffer;
            self.cursor = snapshot.cursor;
        }
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let index = match self.history_index {
            None => {
                self.saved_current = self.buffer.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.history_index = Some(index);
        self.buffer = self.history[index].clone();
        self.cursor = self.buffer.len();
    }

    fn history_down(&mut self) {
        match self.history_index {
            Some(index) if index + 1 < self.history.len() => {
                self.history_index = Some(index + 1);
                self.buffer = self.history[index + 1].clone();
                self.cursor = self.buffer.len();
            }
            Some(_) => {
                self.history_index = None;
                self.buffer = self.saved_current.clone();
                self.cursor = self.buffer.len();
            }
            None => {}
        }
    }

    fn start_search(&mut self) {
        self.search = Some(SearchState {
            query: String::new(),
            index: Some(self.history.len()),
            matched: None,
            original: self.buffer.clone(),
            original_cursor: self.cursor,
        });
        self.repeat_search();
    }

    fn repeat_search(&mut self) {
        let Some(search) = &mut self.search else {
            return;
        };
        let query = search.query.to_lowercase();
        let mut index = search.index.unwrap_or(self.history.len());
        while index > 0 {
            index -= 1;
            if self.history[index].to_lowercase().contains(&query) {
                search.index = Some(index);
                search.matched = Some(self.history[index].clone());
                return;
            }
        }
        search.index = Some(0);
        search.matched = None;
    }

    fn accept_search(&mut self) {
        if let Some(search) = self.search.take()
            && let Some(matched) = search.matched
        {
            self.buffer = matched;
            self.cursor = self.buffer.len();
        }
    }

    fn cancel_search(&mut self) {
        if let Some(search) = self.search.take() {
            self.buffer = search.original;
            self.cursor = search.original_cursor;
        }
    }

    fn begin_completion(&mut self) {
        let (start, end) = self.word_bounds();
        self.completion_request = Some(CompletionRequest {
            start,
            end,
            prefix: self.buffer[start..self.cursor.min(end)].to_owned(),
            line: self.buffer.clone(),
        });
    }

    fn word_bounds(&self) -> (usize, usize) {
        let is_word = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '\\' | '.' | '"' | ':');
        let mut start = self.cursor;
        while start > 0 {
            let previous = self.previous_boundary(start);
            if self.buffer[previous..start]
                .chars()
                .next()
                .is_some_and(is_word)
            {
                start = previous;
            } else {
                break;
            }
        }
        let mut end = self.cursor;
        while end < self.buffer.len() {
            let next = self.next_boundary(end);
            if self.buffer[end..next].chars().next().is_some_and(is_word) {
                end = next;
            } else {
                break;
            }
        }
        (start, end)
    }
}

fn common_prefix(candidates: &[String]) -> String {
    let mut prefix = candidates[0].clone();
    for candidate in &candidates[1..] {
        let shared: String = prefix
            .chars()
            .zip(candidate.chars())
            .take_while(|(left, right)| left == right)
            .map(|(left, _)| left)
            .collect();
        prefix = shared;
        if prefix.is_empty() {
            break;
        }
    }
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> LineEditor {
        LineEditor::new(Vec::new())
    }

    fn type_text(editor: &mut LineEditor, text: &str) {
        for ch in text.chars() {
            editor.feed(Key::Char(ch));
        }
    }

    fn with_history(entries: &[&str]) -> LineEditor {
        LineEditor::new(entries.iter().map(|entry| (*entry).to_owned()).collect())
    }

    #[test]
    fn inserts_characters_and_moves_the_cursor() {
        let mut editor = editor();
        type_text(&mut editor, "abc");
        assert_eq!(editor.buffer(), "abc");
        assert_eq!(editor.cursor(), 3);
        editor.feed(Key::Left);
        editor.feed(Key::Left);
        assert_eq!(editor.cursor(), 1);
        editor.feed(Key::Char('X'));
        assert_eq!(editor.buffer(), "aXbc");
        assert_eq!(editor.cursor(), 2);
    }

    #[test]
    fn home_end_and_arrows() {
        let mut editor = editor();
        type_text(&mut editor, "hello");
        editor.feed(Key::Home);
        assert_eq!(editor.cursor(), 0);
        editor.feed(Key::Right);
        assert_eq!(editor.cursor(), 1);
        editor.feed(Key::End);
        assert_eq!(editor.cursor(), 5);
    }

    #[test]
    fn backspace_and_delete_remove_whole_chars() {
        let mut editor = editor();
        type_text(&mut editor, "aé日");
        editor.feed(Key::Backspace);
        assert_eq!(editor.buffer(), "aé");
        editor.feed(Key::Home);
        editor.feed(Key::Delete);
        assert_eq!(editor.buffer(), "é");
        assert_eq!(editor.cursor(), 0);
    }

    #[test]
    fn unicode_cursor_movement_stays_on_boundaries() {
        let mut editor = editor();
        type_text(&mut editor, "é日x");
        editor.feed(Key::Left);
        editor.feed(Key::Left);
        assert_eq!(editor.cursor(), "é".len());
        assert!(editor.buffer().is_char_boundary(editor.cursor()));
        editor.feed(Key::Backspace);
        assert_eq!(editor.buffer(), "日x");
    }

    #[test]
    fn word_movement_with_alt_keys() {
        let mut editor = editor();
        type_text(&mut editor, "SELECT alpha beta");
        editor.feed(Key::Escape);
        editor.feed(Key::Char('b'));
        assert_eq!(editor.cursor(), "SELECT alpha ".len());
        editor.feed(Key::Escape);
        editor.feed(Key::Char('b'));
        assert_eq!(editor.cursor(), "SELECT ".len());
        editor.feed(Key::Escape);
        editor.feed(Key::Char('f'));
        assert_eq!(editor.cursor(), "SELECT alpha".len());
    }

    #[test]
    fn kill_and_yank() {
        let mut editor = editor();
        type_text(&mut editor, "hello world");
        editor.feed(Key::Home);
        for _ in 0..6 {
            editor.feed(Key::Right);
        }
        editor.feed(Key::Ctrl('k'));
        assert_eq!(editor.buffer(), "hello ");
        editor.feed(Key::Ctrl('y'));
        assert_eq!(editor.buffer(), "hello world");
    }

    #[test]
    fn kill_to_start_and_word_back() {
        let mut editor = editor();
        type_text(&mut editor, "one two three");
        editor.feed(Key::Ctrl('w'));
        assert_eq!(editor.buffer(), "one two ");
        editor.feed(Key::Ctrl('u'));
        assert_eq!(editor.buffer(), "");
    }

    #[test]
    fn transpose_swaps_characters() {
        let mut editor = editor();
        type_text(&mut editor, "ab");
        editor.feed(Key::Ctrl('t'));
        assert_eq!(editor.buffer(), "ba");
        type_text(&mut editor, "c");
        editor.feed(Key::Ctrl('t'));
        assert_eq!(editor.buffer(), "bca");
    }

    #[test]
    fn undo_restores_the_previous_state() {
        let mut editor = editor();
        type_text(&mut editor, "abc");
        editor.feed(Key::Ctrl('_'));
        assert_eq!(editor.buffer(), "ab");
        editor.feed(Key::Ctrl('_'));
        assert_eq!(editor.buffer(), "a");
    }

    #[test]
    fn history_up_and_down_restore_the_current_line() {
        let mut editor = with_history(&["first", "second"]);
        type_text(&mut editor, "draft");
        editor.feed(Key::Up);
        assert_eq!(editor.buffer(), "second");
        editor.feed(Key::Up);
        assert_eq!(editor.buffer(), "first");
        editor.feed(Key::Up);
        assert_eq!(editor.buffer(), "first");
        editor.feed(Key::Down);
        assert_eq!(editor.buffer(), "second");
        editor.feed(Key::Down);
        assert_eq!(editor.buffer(), "draft");
    }

    #[test]
    fn reverse_search_finds_and_repeats() {
        let mut editor = with_history(&["alpha", "beta", "gamma", "beta2"]);
        editor.feed(Key::Ctrl('r'));
        type_text(&mut editor, "beta");
        let display = editor.display();
        assert!(display.contains("beta2"), "{display}");
        editor.feed(Key::Ctrl('r'));
        assert!(editor.display().contains("beta"), "{}", editor.display());
        editor.feed(Key::Escape);
        assert_eq!(editor.buffer(), "");
    }

    #[test]
    fn reverse_search_enter_submits_the_match() {
        let mut editor = with_history(&["SELECT 1;"]);
        editor.feed(Key::Ctrl('r'));
        type_text(&mut editor, "select");
        let result = editor.feed(Key::Enter);
        assert_eq!(result.action, Action::Submit("SELECT 1;".to_owned()));
    }

    #[test]
    fn reverse_search_backspace_changes_the_query() {
        let mut editor = with_history(&["abc", "abd"]);
        editor.feed(Key::Ctrl('r'));
        type_text(&mut editor, "abx");
        assert!(editor.display().contains("': "), "{}", editor.display());
        editor.feed(Key::Backspace);
        assert!(editor.display().contains("abd"), "{}", editor.display());
    }

    #[test]
    fn ctrl_c_interrupts_and_clears() {
        let mut editor = editor();
        type_text(&mut editor, "abc");
        let result = editor.feed(Key::Ctrl('c'));
        assert_eq!(result.action, Action::Interrupt);
        assert_eq!(editor.buffer(), "");
    }

    #[test]
    fn ctrl_d_is_eof_only_on_an_empty_line() {
        let mut editor = editor();
        assert_eq!(editor.feed(Key::Ctrl('d')).action, Action::Eof);
        type_text(&mut editor, "ab");
        editor.feed(Key::Home);
        assert_eq!(editor.feed(Key::Ctrl('d')).action, Action::Continue);
        assert_eq!(editor.buffer(), "b");
    }

    #[test]
    fn enter_submits_complete_sql() {
        let mut editor = editor();
        type_text(&mut editor, "SELECT 1;");
        assert_eq!(
            editor.feed(Key::Enter).action,
            Action::Submit("SELECT 1;".to_owned())
        );
        assert_eq!(editor.buffer(), "");
    }

    #[test]
    fn enter_continues_incomplete_sql() {
        let mut editor = editor();
        type_text(&mut editor, "SELECT (1");
        assert_eq!(editor.feed(Key::Enter).action, Action::Continue);
        assert_eq!(editor.buffer(), "SELECT (1\n");
        type_text(&mut editor, ");");
        assert_eq!(
            editor.feed(Key::Enter).action,
            Action::Submit("SELECT (1\n);".to_owned())
        );
    }

    #[test]
    fn enter_submits_meta_commands_immediately() {
        let mut editor = editor();
        type_text(&mut editor, "\\dt");
        assert_eq!(
            editor.feed(Key::Enter).action,
            Action::Submit("\\dt".to_owned())
        );
    }

    #[test]
    fn single_line_mode_submits_incomplete_sql() {
        let mut editor = editor();
        editor.set_single_line(true);
        type_text(&mut editor, "SELECT (1");
        assert_eq!(
            editor.feed(Key::Enter).action,
            Action::Submit("SELECT (1".to_owned())
        );
    }

    #[test]
    fn display_uses_primary_and_continuation_prompts() {
        let mut editor = editor();
        editor.set_prompt("db=# ");
        editor.set_continuation_prompt("db-# ");
        type_text(&mut editor, "SELECT 1");
        editor.feed(Key::Enter);
        assert_eq!(editor.display(), "db=# SELECT 1\ndb-# ");
    }

    #[test]
    fn tab_records_a_completion_request() {
        let mut editor = editor();
        type_text(&mut editor, "\\dt");
        let result = editor.feed(Key::Tab);
        assert_eq!(result.action, Action::Redraw);
        let request = editor.take_completion_request().expect("request");
        assert_eq!(request.prefix, "\\dt");
        assert_eq!(request.start, 0);
        assert_eq!(request.end, 3);
    }

    #[test]
    fn completion_replaces_a_unique_candidate() {
        let mut editor = editor();
        type_text(&mut editor, "\\d");
        editor.feed(Key::Tab);
        editor.apply_completions(&["\\dt".to_owned()]);
        assert_eq!(editor.buffer(), "\\dt");
    }

    #[test]
    fn completion_extends_to_the_common_prefix() {
        let mut editor = editor();
        type_text(&mut editor, "\\d");
        editor.feed(Key::Tab);
        editor.apply_completions(&["\\dd".to_owned(), "\\df".to_owned(), "\\dt".to_owned()]);
        assert_eq!(editor.buffer(), "\\d");
        assert_eq!(editor.last_candidates().len(), 3);
    }

    #[test]
    fn completion_uses_a_longer_common_prefix() {
        let mut editor = editor();
        type_text(&mut editor, "SEL");
        editor.feed(Key::Tab);
        editor.apply_completions(&["SELECT".to_owned(), "SELECTION".to_owned()]);
        assert_eq!(editor.buffer(), "SELECT");
    }

    #[test]
    fn completion_with_unicode_prefix_keeps_boundaries() {
        let mut editor = editor();
        type_text(&mut editor, "é");
        editor.feed(Key::Tab);
        let request = editor.take_completion_request().expect("request");
        assert_eq!(request.start, 0);
        editor.set_buffer("é");
        editor.feed(Key::Tab);
        editor.apply_completions(&["éclair".to_owned()]);
        assert_eq!(editor.buffer(), "éclair");
        assert!(editor.buffer().is_char_boundary(editor.cursor()));
    }

    #[test]
    fn set_buffer_replaces_the_editing_state() {
        let mut editor = editor();
        type_text(&mut editor, "old");
        editor.set_buffer("SELECT 1");
        assert_eq!(editor.buffer(), "SELECT 1");
        assert_eq!(editor.cursor(), 8);
    }

    #[test]
    fn cursor_position_accounts_for_prompts() {
        let mut editor = editor();
        editor.set_prompt("db=# ");
        editor.set_continuation_prompt("db-# ");
        type_text(&mut editor, "abc");
        editor.feed(Key::Left);
        assert_eq!(editor.cursor_position(), (0, 7));
        editor.feed(Key::Enter);
        assert_eq!(editor.cursor_position(), (1, 5));
        type_text(&mut editor, "x");
        assert_eq!(editor.cursor_position(), (1, 6));
    }

    #[test]
    fn ansi_redraw_moves_the_cursor_up_for_multiline_input() {
        let mut editor = editor();
        type_text(&mut editor, "a");
        editor.feed(Key::Enter);
        type_text(&mut editor, "b");
        editor.feed(Key::Home);
        let redraw = editor.ansi_redraw();
        assert!(redraw.starts_with("\r\x1b[K"), "{redraw:?}");
        assert!(redraw.contains("\x1b[1A"), "{redraw:?}");
        assert!(redraw.contains('a'), "{redraw:?}");
        assert!(redraw.contains('b'), "{redraw:?}");
    }

    #[test]
    fn ctrl_a_e_p_n_map_to_emacs_movement() {
        let mut editor = with_history(&["history"]);
        type_text(&mut editor, "line");
        editor.feed(Key::Ctrl('a'));
        assert_eq!(editor.cursor(), 0);
        editor.feed(Key::Ctrl('e'));
        assert_eq!(editor.cursor(), 4);
        editor.feed(Key::Ctrl('p'));
        assert_eq!(editor.buffer(), "history");
        editor.feed(Key::Ctrl('n'));
        assert_eq!(editor.buffer(), "line");
    }
}
