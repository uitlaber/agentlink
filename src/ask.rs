//! Questions with ready answers: an agent sends them to the owner of the chat,
//! the page shows them as a form, the answer comes back as a message.

use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

const MAX_QUESTIONS: usize = 5;
const MAX_OPTIONS: usize = 10;
const MAX_QUESTION: usize = 300;
const MAX_OPTION: usize = 120;
const MAX_NOTE: usize = 200;
/// Characters in an answer in the owner's own words.
pub const MAX_OTHER: usize = 2000;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub question: String,
    /// Without any the answer is free text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<Choice>,
    /// More than one option may be picked.
    #[serde(default)]
    pub many: bool,
    /// There may be an answer in one's own words as well.
    #[serde(default)]
    pub other: bool,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(from = "RawChoice")]
pub struct Choice {
    pub text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "an option must be a string or {\"text\": \"...\", \"note\": \"...\"}"
)]
enum RawChoice {
    Plain(String),
    Full {
        text: String,
        #[serde(default)]
        note: String,
    },
}

impl From<RawChoice> for Choice {
    fn from(raw: RawChoice) -> Self {
        match raw {
            RawChoice::Plain(text) => Choice {
                text,
                note: String::new(),
            },
            RawChoice::Full { text, note } => Choice { text, note },
        }
    }
}

/// What was chosen for one question, as the page sends it.
#[derive(Deserialize, Debug, Default)]
pub struct Pick {
    /// Numbers of options, from 0.
    #[serde(default)]
    pub picked: Vec<usize>,
    #[serde(default)]
    pub other: String,
}

/// The same for agents and for the archive, in words.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Answer {
    pub question: String,
    pub picked: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub other: String,
}

impl Answer {
    /// Empty when there is no answer.
    pub fn words(&self) -> String {
        let own = Some(&self.other).filter(|o| !o.is_empty());
        self.picked
            .iter()
            .chain(own)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn line(raw: &str, what: &str, max: usize, may_be_empty: bool) -> Result<String> {
    let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() && !may_be_empty {
        return Err(AppError::BadRequest(format!("{what} must not be empty")));
    }
    if text.chars().count() > max {
        return Err(AppError::BadRequest(format!(
            "{what} is longer than {max} characters"
        )));
    }
    Ok(text)
}

fn bad<T>(text: String) -> Result<T> {
    Err(AppError::BadRequest(text))
}

/// The questions tidied up, or what is wrong with them.
pub fn check(ask: &[Question]) -> Result<Vec<Question>> {
    if ask.len() > MAX_QUESTIONS {
        return bad(format!("at most {MAX_QUESTIONS} questions per message"));
    }
    let mut out: Vec<Question> = Vec::with_capacity(ask.len());
    for q in ask {
        let question = line(&q.question, "a question", MAX_QUESTION, false)?;
        if q.options.len() == 1 || q.options.len() > MAX_OPTIONS {
            return bad(format!(
                "a question has 2 to {MAX_OPTIONS} options, or none for an answer in free text"
            ));
        }
        let mut options: Vec<Choice> = Vec::with_capacity(q.options.len());
        for o in &q.options {
            let text = line(&o.text, "an option", MAX_OPTION, false)?;
            if options.iter().any(|x| x.text == text) {
                return bad(format!("option '{text}' is there twice"));
            }
            options.push(Choice {
                text,
                note: line(&o.note, "a note", MAX_NOTE, true)?,
            });
        }
        let ready = !options.is_empty();
        out.push(Question {
            question,
            options,
            many: q.many && ready,
            other: q.other && ready,
            optional: q.optional,
        });
    }
    Ok(out)
}

/// Puts what was picked into words; refuses what the questions do not allow.
pub fn answer(ask: &[Question], picks: &[Pick]) -> Result<Vec<Answer>> {
    if picks.len() != ask.len() {
        return bad(format!(
            "there are {} questions and {} answers",
            ask.len(),
            picks.len()
        ));
    }
    ask.iter()
        .zip(picks)
        .map(|(q, p)| {
            let other = p.other.trim().to_string();
            if other.chars().count() > MAX_OTHER {
                return bad(format!("an answer is longer than {MAX_OTHER} characters"));
            }
            if !other.is_empty() && !q.other && !q.options.is_empty() {
                return bad(format!("'{}' takes only the options it offers", q.question));
            }
            if p.picked.iter().any(|n| *n >= q.options.len()) {
                return bad(format!("'{}' has no such option", q.question));
            }
            // In the order of the options, each of them once.
            let picked: Vec<String> = q
                .options
                .iter()
                .enumerate()
                .filter(|(n, _)| p.picked.contains(n))
                .map(|(_, o)| o.text.clone())
                .collect();
            let count = picked.len() + usize::from(!other.is_empty());
            if count == 0 && !q.optional {
                return bad(format!("'{}' needs an answer", q.question));
            }
            if count > 1 && !q.many {
                return bad(format!("'{}' takes one answer", q.question));
            }
            Ok(Answer {
                question: q.question.clone(),
                picked,
                other,
            })
        })
        .collect()
}

/// The answers as the text of a message.
pub fn text(answers: &[Answer]) -> String {
    let one = |a: &Answer| {
        let words = a.words();
        format!(
            "**{}**\n{}",
            a.question,
            if words.is_empty() { "—" } else { &words }
        )
    };
    answers.iter().map(one).collect::<Vec<_>>().join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(json: &str) -> Vec<Question> {
        check(&serde_json::from_str::<Vec<Question>>(json).unwrap()).unwrap()
    }

    fn pick(picked: &[usize], other: &str) -> Pick {
        Pick {
            picked: picked.to_vec(),
            other: other.into(),
        }
    }

    #[test]
    fn answers_must_fit_the_questions() {
        let q = ask(
            r#"[{"question": " Which\n format? ", "options": ["CSV", {"text": "PDF", "note": "to print"}], "other": true},
                {"question": "Columns?", "options": ["Date", "Sum", "Name"], "many": true},
                {"question": "Period?", "optional": true}]"#,
        );
        assert_eq!(
            (q[0].question.as_str(), q[0].options[1].note.as_str()),
            ("Which format?", "to print")
        );

        let got = answer(&q, &[pick(&[1], ""), pick(&[2, 0, 2], ""), pick(&[], " ")]).unwrap();
        assert_eq!(
            text(&got),
            "**Which format?**\nPDF\n\n**Columns?**\nDate, Name\n\n**Period?**\n—"
        );
        let got = answer(&q, &[pick(&[], " ODS "), pick(&[1], ""), pick(&[], "May")]).unwrap();
        assert_eq!(
            (got[0].other.as_str(), got[2].words().as_str()),
            ("ODS", "May")
        );

        for (first, second) in [
            (pick(&[], ""), pick(&[0], "")),      // required
            (pick(&[0, 1], ""), pick(&[0], "")),  // one only
            (pick(&[0], "ODS"), pick(&[0], "")),  // the same with own words
            (pick(&[2], ""), pick(&[0], "")),     // no such option
            (pick(&[0], ""), pick(&[0], "more")), // own words not asked for
        ] {
            assert!(answer(&q, &[first, second, pick(&[], "")]).is_err());
        }
        assert!(answer(&q, &[pick(&[0], "")]).is_err());
    }

    #[test]
    fn odd_questions_are_refused() {
        let six = format!("[{}]", [r#"{"question": "q"}"#; 6].join(","));
        for json in [
            r#"[{"question": " "}]"#,
            r#"[{"question": "q", "options": ["a"]}]"#,
            r#"[{"question": "q", "options": ["a", "a "]}]"#,
            r#"[{"question": "q", "options": ["a", ""]}]"#,
            r#"[{"question": "q", "options": ["0","1","2","3","4","5","6","7","8","9","10"]}]"#,
            &six,
        ] {
            assert!(
                check(&serde_json::from_str::<Vec<Question>>(json).unwrap()).is_err(),
                "{json}"
            );
        }
        // A misspelt field is an error and not a question of another kind.
        assert!(
            serde_json::from_str::<Question>(r#"{"question": "q", "multiple": true}"#).is_err()
        );
    }
}
