//! Collecting failures that don't stop the work around them.

/// One error out of several, a line each. `Ok` when there are none.
pub fn join(errors: Vec<anyhow::Error>) -> anyhow::Result<()> {
    let lines: Vec<String> = errors.iter().map(|e| format!("{e:#}")).collect();
    match lines.len() {
        0 => Ok(()),
        1 => Err(errors.into_iter().next().expect("there is one")),
        _ => Err(anyhow::Error::msg(lines.join("\n"))),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;

    #[test]
    fn joins_one_line_each() {
        assert!(join(Vec::new()).is_ok());
        let one = join(vec![anyhow!("cause").context("a")]).unwrap_err();
        assert_eq!(format!("{one:#}"), "a: cause");
        let two = join(vec![anyhow!("cause").context("a"), anyhow!("b")]).unwrap_err();
        assert_eq!(format!("{two:#}"), "a: cause\nb");
    }
}
