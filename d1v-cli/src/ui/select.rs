use crossterm::event::{self, KeyCode, KeyModifiers};
use ratatui::text::Line;

use super::widgets::{Answered, SelectItem, SelectList};
use super::{Terminal, as_u16, ctrl_c_hint_line, nav_hint_line};
use crate::error::Error;

/// Maximum number of options rendered at once in an inline prompt.
/// Keeping this bounded prevents long project lists from pushing the prompt
/// below the terminal viewport; the window follows the active option.
const MAX_VISIBLE_OPTIONS: usize = 12;

/// A single choice in a [`Select`] prompt.
pub struct SelectOption<T> {
    label: String,
    description: Option<String>,
    /// The value returned when this option is chosen.
    pub value: T,
}

impl<T> SelectOption<T> {
    pub fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            description: None,
            value,
        }
    }

    #[must_use]
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }
}

/// Key press classified as a select action.
#[derive(Debug, Copy, Clone)]
enum SelectAction {
    /// Move selection up (↑ / k / Shift+Tab).
    Up,
    /// Move selection down (↓ / j / Tab).
    Down,
    /// Jump directly to an option by 1-based number key.
    Jump(usize),
    /// Confirm the current selection (Enter).
    Submit,
    /// Cancel immediately (Esc).
    Cancel,
    /// Ctrl+C pressed.
    CtrlC,
    /// Unhandled key — resets any pending state.
    Other,
}

impl SelectAction {
    /// Reads and classifies one key event.
    ///
    /// Returns `None` for non-key-press events (release, repeat).
    /// Numeric keys beyond `n` options are classified as [`Other`](Self::Other).
    fn read(n: usize) -> std::io::Result<Option<Self>> {
        let Some(key) = event::read()?.as_key_press_event() else {
            return Ok(None);
        };

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        Ok(Some(match key.code {
            KeyCode::Enter => Self::Submit,
            KeyCode::Esc => Self::Cancel,
            KeyCode::Char('c') if ctrl => Self::CtrlC,
            KeyCode::Up | KeyCode::BackTab => Self::Up,
            KeyCode::Char('k') if !ctrl => Self::Up,
            KeyCode::Down | KeyCode::Tab => Self::Down,
            KeyCode::Char('j') if !ctrl => Self::Down,
            KeyCode::Char(c @ '1'..='9') if !ctrl => {
                let idx = (c as usize) - ('1' as usize);
                if idx < n {
                    Self::Jump(idx)
                } else {
                    Self::Other
                }
            }
            _ => Self::Other,
        }))
    }
}

/// Event loop state for [`Select`].
struct State {
    selected: usize,
    exit_pending: bool,
}

/// Outcome of handling a [`SelectAction`].
enum Outcome {
    /// User confirmed selection.
    Submit,
    /// User pressed Esc.
    Cancel,
    /// Double Ctrl+C.
    Interrupt,
}

impl State {
    fn new(n: usize, default: Option<usize>) -> Self {
        Self {
            selected: default.unwrap_or(0).min(n - 1),
            exit_pending: false,
        }
    }

    /// Processes an action. Returns `Some` if the prompt should end.
    fn handle(&mut self, action: SelectAction, n: usize) -> Option<Outcome> {
        match action {
            SelectAction::Submit => Some(Outcome::Submit),
            SelectAction::Cancel => Some(Outcome::Cancel),
            SelectAction::CtrlC => {
                if self.exit_pending {
                    Some(Outcome::Interrupt)
                } else {
                    self.exit_pending = true;
                    None
                }
            }
            SelectAction::Up => {
                self.exit_pending = false;
                self.selected = if self.selected == 0 {
                    n - 1
                } else {
                    self.selected - 1
                };
                None
            }
            SelectAction::Down => {
                self.exit_pending = false;
                self.selected = (self.selected + 1) % n;
                None
            }
            SelectAction::Jump(idx) => {
                self.exit_pending = false;
                self.selected = idx;
                None
            }
            SelectAction::Other => {
                self.exit_pending = false;
                None
            }
        }
    }
}

fn visible_window(selected: usize, total: usize, visible: usize) -> std::ops::Range<usize> {
    assert!(total > 0 && visible > 0 && visible <= total);
    let start = selected
        .saturating_sub(visible / 2)
        .min(total.saturating_sub(visible));
    start..start + visible
}

/// Vertical list selector prompt.
pub struct Select<T> {
    label: String,
    description: Option<String>,
    options: Vec<SelectOption<T>>,
    default: Option<usize>,
}

impl<T> Select<T> {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            description: None,
            options: Vec::new(),
            default: None,
        }
    }

    #[must_use]
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    #[must_use]
    pub fn option(mut self, opt: SelectOption<T>) -> Self {
        self.options.push(opt);
        self
    }

    #[must_use]
    pub fn options(mut self, opts: impl IntoIterator<Item = SelectOption<T>>) -> Self {
        self.options.extend(opts);
        self
    }

    #[must_use]
    pub fn default_index(mut self, idx: usize) -> Self {
        self.default = Some(idx);
        self
    }

    fn build_widget<'a>(
        &'a self,
        items: &'a [SelectItem<'a>],
        selected: usize,
        hint: Line<'a>,
    ) -> SelectList<'a> {
        let mut widget = SelectList::new(&self.label, items)
            .selected(selected)
            .hint(hint);
        if let Some(desc) = self.description.as_deref() {
            widget = widget.description(desc);
        }
        widget
    }

    /// Runs the interactive select loop and returns the chosen value.
    pub fn prompt(mut self) -> Result<T, Error> {
        let n = self.options.len();
        assert!(n > 0, "Select must have at least one option");

        let mut state = State::new(n, self.default);

        // Snapshot labels so the render loop can borrow them independently of `options`.
        let display: Vec<(String, Option<String>)> = self
            .options
            .iter()
            .map(|option| (option.label.clone(), option.description.clone()))
            .collect();

        let visible_count = n.min(MAX_VISIBLE_OPTIONS);
        let Some(mut term) = Terminal::open(
            as_u16(visible_count) + 6 + if self.description.is_some() { 2 } else { 0 },
        ) else {
            let idx = super::line::select(
                &self.label,
                self.description.as_deref(),
                &display,
                self.default,
            )?;
            return Ok(self.options.remove(idx).value);
        };

        loop {
            let hint = if state.exit_pending {
                ctrl_c_hint_line()
            } else {
                nav_hint_line()
            };

            let window = visible_window(state.selected, n, visible_count);
            let window_start = window.start;
            let items: Vec<SelectItem<'_>> = display[window]
                .iter()
                .map(|(label, desc)| SelectItem {
                    label: label.as_str(),
                    description: desc.as_deref(),
                })
                .collect();

            let selected = state.selected;
            let selected_in_window = selected - window_start;
            term.render(&self.build_widget(&items, selected_in_window, hint))?;

            let Some(action) = SelectAction::read(n)? else {
                continue;
            };

            match state.handle(action, n) {
                Some(Outcome::Submit) => {
                    let option = self.options.remove(selected);
                    term.commit(&Answered::new(&self.label, &display[selected].0));
                    return Ok(option.value);
                }
                Some(Outcome::Cancel) => {
                    term.finish(&self.build_widget(&items, selected_in_window, nav_hint_line()))?;
                    return Err(Error::Canceled);
                }
                Some(Outcome::Interrupt) => {
                    term.finish(&self.build_widget(
                        &items,
                        selected_in_window,
                        ctrl_c_hint_line(),
                    ))?;
                    return Err(Error::Interrupted);
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_VISIBLE_OPTIONS, State, visible_window};

    #[test]
    fn visible_window_keeps_selected_option_visible_in_long_list() {
        let total = 30;
        let window = visible_window(29, total, MAX_VISIBLE_OPTIONS);
        assert_eq!(window, 18..30);
        assert!(window.contains(&29));
    }

    #[test]
    fn visible_window_centers_selection_when_possible() {
        assert_eq!(visible_window(10, 30, MAX_VISIBLE_OPTIONS), 4..16);
    }

    #[test]
    fn navigation_reaches_the_last_project_in_a_long_list() {
        let mut state = State::new(30, None);
        for _ in 0..29 {
            state.handle(super::SelectAction::Down, 30);
        }
        assert_eq!(state.selected, 29);
        assert!(visible_window(state.selected, 30, MAX_VISIBLE_OPTIONS).contains(&29));
    }
}
