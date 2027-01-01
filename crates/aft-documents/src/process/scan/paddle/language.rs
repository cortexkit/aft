use icu_properties::{props::Script, CodePointMapData, CodePointMapDataBorrowed};

use crate::scans::quality::{Observation, Selected};

#[derive(Default)]
struct Letters {
    supported: usize,
    unsupported: usize,
}

impl Letters {
    fn count(text: &str, scripts: &CodePointMapDataBorrowed<'_, Script>) -> Self {
        let mut count = Self::default();
        for ch in text.chars().filter(|ch| ch.is_alphabetic()) {
            match scripts.get(ch) {
                Script::Latin | Script::Han | Script::Hiragana | Script::Katakana => {
                    count.supported += 1;
                }
                _ => count.unsupported += 1,
            }
        }
        count
    }

    fn mostly_unsupported(&self) -> bool {
        self.unsupported > self.supported
    }
}

pub(super) fn select(mut observation: Observation) -> Selected {
    // The model can produce high confidence even while omitting Greek letters.
    // A majority test leaves individual symbols in Latin formulas alone.
    let scripts = CodePointMapData::<Script>::new();
    let metrics = observation.metrics();
    let mut total = Letters::default();
    observation.lines.retain(|line| {
        let letters = Letters::count(&line.text, &scripts);
        total.supported += letters.supported;
        total.unsupported += letters.unsupported;
        !letters.mostly_unsupported()
    });
    if total.mostly_unsupported() || !observation.accepted() {
        return Selected::Rejected(metrics);
    }
    if observation.lines.len() < metrics.lines {
        Selected::Partial(observation)
    } else {
        Selected::Accepted(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scans::order::Line;

    fn observation(lines: &[&str]) -> Observation {
        Observation {
            lines: lines
                .iter()
                .map(|text| Line {
                    text: (*text).into(),
                    confidence: 1.0,
                    left: 0.1,
                    right: 0.9,
                    bottom: 0.1,
                    top: 0.2,
                })
                .collect(),
            covered: Some(1.0),
            unread: 0,
        }
    }

    #[test]
    fn scan_refuses_fluent_looking_lines_in_unsupported_scripts() {
        for text in ["Ελληνικά 2025", "Русский 1924", "العربية 450"] {
            assert!(
                matches!(select(observation(&[text])), Selected::Rejected(_)),
                "{text}"
            );
        }
    }

    #[test]
    fn scan_keeps_formula_symbols_but_leaves_out_unsupported_lines() {
        let line = "The parameter α and 32 Ω define the coefficient µ.";
        let result = select(observation(&[line, "Ελληνικά 2025", "計算のカタカナ"]));
        let Selected::Partial(partial) = result else {
            panic!("expected a partial scan")
        };
        assert_eq!(
            partial
                .lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            [line, "計算のカタカナ"]
        );
    }
}
