//! Pure parser for the local `/goal` command cluster.

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum GoalCommand {
    Status,
    Set {
        token_budget: Option<u64>,
        objective: String,
    },
    Pause,
    Resume,
    Clear,
    Budget {
        token_budget: Option<u64>,
    },
}

/// Parses a `/goal` command, leaving unrelated input to the caller.
pub(crate) fn parse(input: &str) -> Result<Option<GoalCommand>, String> {
    let input = input.trim_start_matches(char::is_whitespace);
    let Some(after_prefix) = input.strip_prefix("/goal") else {
        return Ok(None);
    };
    if !after_prefix.is_empty() && !after_prefix.chars().next().is_some_and(char::is_whitespace) {
        return Ok(None);
    }

    let command_text = after_prefix.trim_start_matches(char::is_whitespace);
    if command_text.is_empty() {
        return Ok(Some(GoalCommand::Status));
    }

    let (verb, arguments) = take_word(command_text);
    let arguments = arguments.trim_start_matches(char::is_whitespace);
    let command = match verb {
        "status" if arguments.is_empty() => GoalCommand::Status,
        "status" => return Err("/goal status accepts no arguments".to_owned()),
        "set" => parse_set(arguments)?,
        "pause" if arguments.is_empty() => GoalCommand::Pause,
        "pause" => return Err("/goal pause accepts no arguments".to_owned()),
        "resume" if arguments.is_empty() => GoalCommand::Resume,
        "resume" => return Err("/goal resume accepts no arguments".to_owned()),
        "clear" if arguments.is_empty() => GoalCommand::Clear,
        "clear" => return Err("/goal clear accepts no arguments".to_owned()),
        "budget" => parse_budget(arguments)?,
        _ => return Err(format!("unknown /goal command: {verb}")),
    };
    Ok(Some(command))
}

fn parse_set(arguments: &str) -> Result<GoalCommand, String> {
    if arguments.is_empty() {
        return Err("/goal set requires an objective".to_owned());
    }

    let (first, remainder) = take_word(arguments);
    let (token_budget, objective) = if first == "--tokens" {
        let remainder = remainder.trim_start_matches(char::is_whitespace);
        if remainder.is_empty() {
            return Err("/goal set --tokens requires a positive integer".to_owned());
        }
        let (value, after_value) = take_word(remainder);
        let token_budget = parse_positive_integer(value, "/goal set --tokens")?;
        let objective = after_value.trim_start_matches(char::is_whitespace);
        (Some(token_budget), objective)
    } else {
        (None, arguments)
    };

    if objective.trim().is_empty() {
        return Err("/goal set requires an objective".to_owned());
    }

    Ok(GoalCommand::Set {
        token_budget,
        objective: objective.to_owned(),
    })
}

fn parse_budget(arguments: &str) -> Result<GoalCommand, String> {
    if arguments.is_empty() {
        return Err("/goal budget requires a positive integer or none".to_owned());
    }
    let (value, remainder) = take_word(arguments);
    if !remainder.trim().is_empty() {
        return Err("/goal budget accepts exactly one value".to_owned());
    }
    let token_budget = if value == "none" {
        None
    } else {
        Some(parse_positive_integer(value, "/goal budget")?)
    };
    Ok(GoalCommand::Budget { token_budget })
}

fn parse_positive_integer(value: &str, context: &str) -> Result<u64, String> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{context} requires a positive integer"));
    }
    match value.parse::<u64>() {
        Ok(value) if value > 0 => Ok(value),
        _ => Err(format!("{context} requires a positive integer")),
    }
}

fn take_word(input: &str) -> (&str, &str) {
    match input.find(char::is_whitespace) {
        Some(index) => (&input[..index], &input[index..]),
        None => (input, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::{GoalCommand, parse};

    #[test]
    fn parses_status_and_lifecycle_commands() {
        assert_eq!(parse("/goal").unwrap(), Some(GoalCommand::Status));
        assert_eq!(parse("/goal status").unwrap(), Some(GoalCommand::Status));
        assert_eq!(parse("/goal pause").unwrap(), Some(GoalCommand::Pause));
        assert_eq!(parse("/goal resume").unwrap(), Some(GoalCommand::Resume));
        assert_eq!(parse("/goal clear").unwrap(), Some(GoalCommand::Clear));
    }

    #[test]
    fn preserves_objective_spacing_and_optional_budget() {
        assert_eq!(
            parse("/goal set   finish   the   migration  ").unwrap(),
            Some(GoalCommand::Set {
                token_budget: None,
                objective: "finish   the   migration  ".to_owned(),
            })
        );
        assert_eq!(
            parse("/goal set --tokens 1200 finish   the migration").unwrap(),
            Some(GoalCommand::Set {
                token_budget: Some(1200),
                objective: "finish   the migration".to_owned(),
            })
        );
    }

    #[test]
    fn parses_budget_values_and_ignores_other_input() {
        assert_eq!(
            parse("/goal budget 42").unwrap(),
            Some(GoalCommand::Budget {
                token_budget: Some(42),
            })
        );
        assert_eq!(
            parse("/goal budget none").unwrap(),
            Some(GoalCommand::Budget { token_budget: None })
        );
        assert_eq!(parse("please /goal status").unwrap(), None);
        assert_eq!(parse("/goalkeeper status").unwrap(), None);
    }

    #[test]
    fn rejects_missing_arguments_and_invalid_budgets() {
        for input in [
            "/goal set",
            "/goal set --tokens 100",
            "/goal set --tokens 0 objective",
            "/goal set --tokens 1x objective",
            "/goal budget",
            "/goal budget 0",
            "/goal budget 1x",
            "/goal budget none extra",
        ] {
            assert!(parse(input).is_err(), "accepted {input:?}");
        }
    }
}
