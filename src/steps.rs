//! Progress of a longer job: one message whose list of steps its author
//! updates in place.

use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

const MAX_STEPS: usize = 20;
const MAX_TEXT: usize = 200;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Wait,
    Now,
    Done,
    Failed,
}

/// A step as an agent sends it.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct NewStep {
    pub text: String,
    #[serde(default)]
    pub state: State,
    #[serde(default)]
    pub note: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Step {
    pub text: String,
    pub state: State,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// When it became "now", unix time; the server keeps the clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
}

impl Step {
    /// How long it took, once that is known.
    pub fn seconds(&self) -> Option<i64> {
        Some((self.ended? - self.started?).max(0))
    }
}

/// What is kept with the message.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Progress {
    pub steps: Vec<Step>,
    pub updated: i64,
}

fn line(raw: &str, what: &str) -> Result<String> {
    let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > MAX_TEXT {
        return Err(AppError::BadRequest(format!(
            "{what} is longer than {MAX_TEXT} characters"
        )));
    }
    Ok(text)
}

/// The new list, with the times of steps that were there before.
pub fn update(old: &[Step], new: &[NewStep], ts: i64) -> Result<Progress> {
    if new.is_empty() || new.len() > MAX_STEPS {
        return Err(AppError::BadRequest(format!(
            "a list has 1 to {MAX_STEPS} steps"
        )));
    }
    let mut steps: Vec<Step> = Vec::with_capacity(new.len());
    for s in new {
        let text = line(&s.text, "a step")?;
        if text.is_empty() {
            return Err(AppError::BadRequest("a step must not be empty".into()));
        }
        if steps.iter().any(|x| x.text == text) {
            return Err(AppError::BadRequest(format!(
                "step '{text}' is there twice"
            )));
        }
        let was = old.iter().find(|x| x.text == text);
        let started = was.and_then(|x| x.started);
        let (started, ended) = match s.state {
            State::Wait => (None, None),
            State::Now => (
                if was.is_some_and(|x| x.state == State::Now) {
                    started
                } else {
                    Some(ts)
                },
                None,
            ),
            end => (
                started,
                was.filter(|x| x.state == end)
                    .and_then(|x| x.ended)
                    .or(Some(ts)),
            ),
        };
        steps.push(Step {
            text,
            state: s.state,
            note: line(&s.note, "a note")?,
            started,
            ended,
        });
    }
    Ok(Progress { steps, updated: ts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(states: &[State]) -> Vec<NewStep> {
        states
            .iter()
            .enumerate()
            .map(|(i, s)| NewStep {
                text: format!("step {i}"),
                state: *s,
                note: String::new(),
            })
            .collect()
    }

    #[test]
    fn the_server_keeps_the_clock() {
        use State::*;
        let a = update(&[], &list(&[Now, Wait]), 100).unwrap().steps;
        let b = update(&a, &list(&[Done, Now]), 140).unwrap().steps;
        assert_eq!((b[0].seconds(), b[1].started), (Some(40), Some(140)));
        // Saying the same again changes no times.
        let c = update(&b, &list(&[Done, Now, Wait]), 200).unwrap().steps;
        assert_eq!((c[0].seconds(), c[1].started), (Some(40), Some(140)));
        // Taken up once more, it is timed anew; never started, it has no time.
        let d = update(&c, &list(&[Now, Failed, Done]), 300).unwrap().steps;
        assert_eq!(
            (d[0].started, d[1].seconds(), d[2].seconds()),
            (Some(300), Some(160), None)
        );
    }

    #[test]
    fn odd_lists_are_refused() {
        assert!(update(&[], &[], 1).is_err());
        assert!(update(&[], &list(&[State::Wait; 21]), 1).is_err());
        let mut twice = list(&[State::Wait; 2]);
        twice[1].text = " step  0".into();
        assert!(update(&[], &twice, 1).is_err());
        assert!(serde_json::from_str::<NewStep>(r#"{"text": "x", "state": "finished"}"#).is_err());
    }
}
