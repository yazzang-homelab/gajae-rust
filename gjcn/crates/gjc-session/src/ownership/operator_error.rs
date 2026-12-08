//! Operator-facing text for errors raised by session operations.
//!
//! Ported 1:1 from upstream `packages/coding-agent/src/session/operator-error-message.ts`.

/// Trait implemented by session persistence and ownership errors carrying fixed, path-free
/// operator-facing text alongside a stable machine code.
pub trait OperatorError {
    /// Stable machine code (e.g. `"session_held"`, `"managed_append_identity_mismatch"`).
    fn machine_code(&self) -> &str;
    /// Fixed, path-free human explanation including recovery instructions.
    fn operator_message(&self) -> Option<&str>;
}

/// Compose an outer wrapper message with an inner operator message for local surfaces
/// (TUI, print mode, CLI stderr), mirroring upstream `composeOperatorMessage`.
pub fn compose_operator_message(
    outer_message: &str,
    inner_code: &str,
    inner_message: &str,
    operator_message: &str,
) -> String {
    let outer = outer_message.trim();
    let reraise = outer.is_empty() || outer == inner_message || outer == inner_code;
    if reraise {
        return operator_message.to_string();
    }
    let ends_punct = outer.ends_with(['.', '!', '?']);
    if ends_punct {
        format!("{outer} {operator_message}")
    } else {
        format!("{outer}. {operator_message}")
    }
}

/// Boundary-safe operator text for SDK, ACP and other protocol surfaces: returns `Some` only
/// when the wrapper purely re-raised the inner refusal (never leaks wrapper local paths).
pub fn find_operator_message<'a>(
    outer_message: &str,
    inner_code: &str,
    inner_message: &str,
    operator_message: &'a str,
) -> Option<&'a str> {
    let op = operator_message.trim();
    if op.is_empty() {
        return None;
    }
    let outer = outer_message.trim();
    let reraise = outer.is_empty() || outer == inner_message || outer == inner_code;
    reraise.then_some(op)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_and_find_operator_message() {
        let op = "Session abc is open for writing in another process.";
        assert_eq!(compose_operator_message("session_held", "session_held", "session_held", op), op);
        assert_eq!(find_operator_message("session_held", "session_held", "session_held", op), Some(op));
        assert_eq!(
            compose_operator_message("Rollback failed", "session_held", "session_held", op),
            format!("Rollback failed. {op}")
        );
        assert_eq!(
            compose_operator_message("Rollback failed!", "session_held", "session_held", op),
            format!("Rollback failed! {op}")
        );
        assert_eq!(
            find_operator_message("Rollback failed at /secret/path", "session_held", "session_held", op),
            None
        );
    }
}
