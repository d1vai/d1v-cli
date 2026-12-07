use super::input::InputState;
use super::prompt::PendingPrompt;
use super::widgets::{Canceled, Prompt};
use super::{Action, Terminal, Validator};
use crate::error::Error;

/// Single-line text prompt with optional validation.
pub struct Text {
    label: String,
    validator: Option<Box<Validator>>,
}

impl Text {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            validator: None,
        }
    }

    #[must_use]
    pub fn with_validator(mut self, f: impl Fn(&str) -> Result<(), String> + 'static) -> Self {
        self.validator = Some(Box::new(f));
        self
    }

    /// Runs the prompt and returns the entered text.
    pub fn prompt(self) -> Result<String, Error> {
        Ok(self.prompt_pending()?.commit())
    }

    /// Runs the prompt but defers committing the answered line.
    ///
    /// Returns a [`PendingPrompt`] that can animate a spinner while an async
    /// operation runs, or be committed immediately via [`PendingPrompt::commit`].
    pub fn prompt_pending(self) -> Result<PendingPrompt, Error> {
        let mut input = InputState::new();
        let mut error: Option<String> = None;
        let Some(mut term) = Terminal::open(1) else {
            let value = super::line::text(&self.label, self.validator.as_deref())?;
            return Ok(PendingPrompt::detached(self.label, value));
        };

        loop {
            loop {
                let mut prompt = Prompt::new(&self.label, input.text(), input.cursor_col());
                if let Some(msg) = error.as_deref() {
                    prompt = prompt.error(msg);
                }
                term.render(&prompt)?;

                match Action::read()? {
                    Some(Action::Submit) => break,
                    Some(Action::Cancel) => {
                        term.commit(&Canceled::new(&self.label, input.text()));
                        return Err(Error::Canceled);
                    }
                    Some(Action::Input(key)) => input.handle_key(&key),
                    None => {}
                }
            }

            if let Some(ref validator) = self.validator
                && let Err(msg) = validator(input.text())
            {
                error = Some(msg);
                continue;
            }

            return Ok(PendingPrompt::new(
                term,
                self.label,
                input.text(),
                input.text(),
            ));
        }
    }
}
