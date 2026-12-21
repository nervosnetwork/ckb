//! Shared by the Sync replay worker and the offline DST report reader.
//! Only fully verified rounds contribute to coverage.
pub fn verified_rounds<'a>(
    lines: &[&'a str],
    rounds: usize,
    interrupted: bool,
) -> Result<Vec<(&'a str, &'a str)>, String> {
    let mut events = lines.iter().copied().peekable();
    let seed = events.next().ok_or("missing seed")?;
    let mut pairs = Vec::new();
    for index in 0..2 * rounds {
        if index == rounds {
            let partial = if interrupted {
                let attempt = events.next().ok_or("missing interrupted attempt")?;
                let interruption = events.next().ok_or("missing interruption")?;
                if events.next() != Some(seed) {
                    return Err("restart seed changed".into());
                }
                Some((attempt, interruption))
            } else {
                None
            };
            let tip = events
                .next()
                .and_then(|line| line.strip_prefix("reopened "))
                .filter(|tip| !tip.is_empty())
                .ok_or("missing reopen checkpoint")?;
            if let Some((attempt, interruption)) = partial {
                if interruption != format!("interrupted round={index} tip={tip}") {
                    return Err("wrong interrupted round or tip".into());
                }
                if events.peek() != Some(&attempt) {
                    return Err("retry inputs changed".into());
                }
            }
        }
        let start = events.next().ok_or("missing round start")?;
        if !start.starts_with(&format!("round={index} ")) {
            return Err(format!("wrong round start {index}"));
        }
        let verified = events.next().ok_or("missing verified round")?;
        if !verified.starts_with(&format!("verified round={index} "))
            || !verified.ends_with(&format!(" pool={}", index % rounds + 1))
        {
            return Err(format!("wrong verified round {index}"));
        }
        pairs.push((start, verified));
    }
    if !events.next().is_some_and(|s| {
        s.strip_prefix("complete ")
            .is_some_and(|tip| !tip.is_empty())
    }) || events.next().is_some()
    {
        return Err("expected a final complete checkpoint".into());
    }
    Ok(pairs)
}
