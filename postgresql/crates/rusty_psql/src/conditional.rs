//! `\if` / `\elif` / `\else` / `\endif` scripting state.
//!
//! Conditions are evaluated by [`evaluate_condition`] and the nesting is
//! tracked by [`ConditionalStack`]. A stack frame remembers whether its parent
//! branch is active, whether any branch has been taken yet, and whether an
//! `\else` has been seen, so `\elif` and `\else` behave like psql's.

use std::fmt;

/// Maximum `\if` nesting depth.
pub const MAX_NESTING: usize = 100;

/// An error in a conditional script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConditionalError {
    /// `\elif` without a matching `\if`, or after `\else`.
    UnexpectedElif,
    /// `\else` without a matching `\if`, or a second `\else`.
    UnexpectedElse,
    /// `\endif` without a matching `\if`.
    UnexpectedEndif,
    /// Input ended inside an `\if` block.
    Unterminated,
    /// More than [`MAX_NESTING`] blocks are open.
    NestingTooDeep,
    /// The condition is not a recognised boolean.
    InvalidCondition(String),
}

impl fmt::Display for ConditionalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedElif => f.write_str("\\elif without matching \\if"),
            Self::UnexpectedElse => f.write_str("\\else without matching \\if"),
            Self::UnexpectedEndif => f.write_str("\\endif without matching \\if"),
            Self::Unterminated => f.write_str("unterminated \\if block"),
            Self::NestingTooDeep => {
                write!(f, "\\if blocks nested more than {MAX_NESTING} deep")
            }
            Self::InvalidCondition(condition) => {
                write!(f, "invalid boolean value: \"{condition}\"")
            }
        }
    }
}

impl std::error::Error for ConditionalError {}

#[derive(Clone, Debug)]
struct Frame {
    parent_active: bool,
    active: bool,
    branch_taken: bool,
    seen_else: bool,
}

/// The open `\if` blocks.
#[derive(Clone, Debug, Default)]
pub struct ConditionalStack {
    frames: Vec<Frame>,
}

impl ConditionalStack {
    /// Creates an empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether commands are currently executed.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.frames.last().is_none_or(|frame| frame.active)
    }

    /// Number of open `\if` blocks.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    /// Whether an `\elif` expression needs to be evaluated.
    #[must_use]
    pub fn needs_elif_condition(&self) -> bool {
        self.frames
            .last()
            .is_some_and(|frame| frame.parent_active && !frame.branch_taken && !frame.seen_else)
    }

    /// Handles `\if`.
    ///
    /// # Errors
    ///
    /// Returns [`ConditionalError::NestingTooDeep`] past [`MAX_NESTING`].
    pub fn push(&mut self, condition: bool) -> Result<(), ConditionalError> {
        if self.frames.len() >= MAX_NESTING {
            return Err(ConditionalError::NestingTooDeep);
        }
        let parent_active = self.is_active();
        let active = parent_active && condition;
        self.frames.push(Frame {
            parent_active,
            active,
            branch_taken: active,
            seen_else: false,
        });
        Ok(())
    }

    /// Handles `\elif`.
    ///
    /// # Errors
    ///
    /// Returns [`ConditionalError::UnexpectedElif`] without an open `\if` or
    /// after `\else`.
    pub fn elif(&mut self, condition: bool) -> Result<(), ConditionalError> {
        let Some(frame) = self.frames.last_mut() else {
            return Err(ConditionalError::UnexpectedElif);
        };
        if frame.seen_else {
            return Err(ConditionalError::UnexpectedElif);
        }
        if frame.parent_active && !frame.branch_taken {
            frame.active = condition;
            frame.branch_taken = condition;
        } else {
            frame.active = false;
        }
        Ok(())
    }

    /// Handles `\else`.
    ///
    /// # Errors
    ///
    /// Returns [`ConditionalError::UnexpectedElse`] without an open `\if` or
    /// after a previous `\else`.
    pub fn else_branch(&mut self) -> Result<(), ConditionalError> {
        let Some(frame) = self.frames.last_mut() else {
            return Err(ConditionalError::UnexpectedElse);
        };
        if frame.seen_else {
            return Err(ConditionalError::UnexpectedElse);
        }
        frame.seen_else = true;
        frame.active = frame.parent_active && !frame.branch_taken;
        frame.branch_taken = true;
        Ok(())
    }

    /// Handles `\endif`.
    ///
    /// # Errors
    ///
    /// Returns [`ConditionalError::UnexpectedEndif`] when no block is open.
    pub fn pop(&mut self) -> Result<(), ConditionalError> {
        self.frames
            .pop()
            .map(|_| ())
            .ok_or(ConditionalError::UnexpectedEndif)
    }

    /// Checks that every block was closed at end of input.
    ///
    /// # Errors
    ///
    /// Returns [`ConditionalError::Unterminated`] when a block is still open.
    pub fn finish(&self) -> Result<(), ConditionalError> {
        if self.frames.is_empty() {
            Ok(())
        } else {
            Err(ConditionalError::Unterminated)
        }
    }
}

/// Evaluates a `\if` expression.
///
/// Accepted values are `true`/`false`, `t`/`f`, `yes`/`no`, `on`/`off` and
/// `1`/`0`, case-insensitively. An empty expression is false. These are the
/// textual forms PostgreSQL uses for boolean results.
///
/// # Errors
///
/// Returns [`ConditionalError::InvalidCondition`] for any other value.
pub fn evaluate_condition(expression: &str) -> Result<bool, ConditionalError> {
    let expression = expression.trim();
    if expression.is_empty() {
        return Ok(false);
    }
    match expression.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "on" | "1" => Ok(true),
        "false" | "f" | "no" | "off" | "0" => Ok(false),
        other => Err(ConditionalError::InvalidCondition(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truthiness_follows_psql() {
        for value in ["true", "TRUE", "t", "yes", "on", "1"] {
            assert_eq!(evaluate_condition(value), Ok(true), "{value}");
        }
        for value in ["false", "FALSE", "f", "no", "off", "0"] {
            assert_eq!(evaluate_condition(value), Ok(false), "{value}");
        }
        assert_eq!(evaluate_condition("   "), Ok(false));
        assert_eq!(
            evaluate_condition("maybe"),
            Err(ConditionalError::InvalidCondition("maybe".to_owned()))
        );
    }

    #[test]
    fn simple_if_else() {
        let mut stack = ConditionalStack::new();
        assert!(stack.is_active());
        stack.push(true).unwrap();
        assert!(stack.is_active());
        stack.else_branch().unwrap();
        assert!(!stack.is_active());
        stack.pop().unwrap();
        assert!(stack.is_active());
    }

    #[test]
    fn elif_takes_the_first_true_branch() {
        let mut stack = ConditionalStack::new();
        stack.push(false).unwrap();
        assert!(!stack.is_active());
        assert!(stack.needs_elif_condition());
        stack.elif(true).unwrap();
        assert!(stack.is_active());
        assert!(!stack.needs_elif_condition());
        stack.elif(true).unwrap();
        assert!(!stack.is_active());
        stack.pop().unwrap();
    }

    #[test]
    fn else_after_taken_branch_is_inactive() {
        let mut stack = ConditionalStack::new();
        stack.push(true).unwrap();
        stack.else_branch().unwrap();
        assert!(!stack.is_active());
        stack.pop().unwrap();
    }

    #[test]
    fn nested_blocks_respect_the_parent() {
        let mut stack = ConditionalStack::new();
        stack.push(false).unwrap();
        stack.push(true).unwrap();
        assert!(!stack.is_active());
        stack.pop().unwrap();
        assert!(!stack.is_active());
        stack.pop().unwrap();
        assert!(stack.is_active());
    }

    #[test]
    fn unbalanced_commands_are_errors() {
        let mut stack = ConditionalStack::new();
        assert_eq!(stack.pop(), Err(ConditionalError::UnexpectedEndif));
        assert_eq!(stack.elif(true), Err(ConditionalError::UnexpectedElif));
        assert_eq!(stack.else_branch(), Err(ConditionalError::UnexpectedElse));
    }

    #[test]
    fn double_else_and_elif_after_else_are_errors() {
        let mut stack = ConditionalStack::new();
        stack.push(true).unwrap();
        stack.else_branch().unwrap();
        assert_eq!(stack.else_branch(), Err(ConditionalError::UnexpectedElse));
        assert_eq!(stack.elif(true), Err(ConditionalError::UnexpectedElif));
    }

    #[test]
    fn unterminated_block_is_reported_at_end() {
        let mut stack = ConditionalStack::new();
        stack.push(true).unwrap();
        assert_eq!(stack.finish(), Err(ConditionalError::Unterminated));
        stack.pop().unwrap();
        assert_eq!(stack.finish(), Ok(()));
    }

    #[test]
    fn nesting_is_limited() {
        let mut stack = ConditionalStack::new();
        for _ in 0..MAX_NESTING {
            stack.push(true).unwrap();
        }
        assert_eq!(stack.push(true), Err(ConditionalError::NestingTooDeep));
    }

    #[test]
    fn error_messages_are_clear() {
        assert_eq!(
            ConditionalError::UnexpectedEndif.to_string(),
            "\\endif without matching \\if"
        );
        assert_eq!(
            ConditionalError::InvalidCondition("x".to_owned()).to_string(),
            "invalid boolean value: \"x\""
        );
    }
}
