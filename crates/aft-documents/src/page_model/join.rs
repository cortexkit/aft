use std::collections::{BTreeMap, HashMap, HashSet};

use super::{math, numbers, table, Block, Kind, SimplePage};

const MAX_PAGE_TEXT: usize = 256 * 1024;
const MAX_OFFER_COLUMNS: usize = 16;
const TEXT_MARK: &str = "[text, read by a model]\n";

pub struct Reading {
    pub block: Block,
    /// Only complete, nonempty block replies are passed here.
    pub text: String,
}

pub struct Joined {
    pub text: String,
    /// Each reading has its place in the text.
    pub used_all: bool,
}

pub fn join(page: &SimplePage, size: (u32, u32), readings: &[Reading]) -> Option<Joined> {
    let mut used = 0;
    let mut at = BTreeMap::<usize, Vec<String>>::new();
    let mut removed = HashSet::new();
    let mut inserted_bytes = 0;
    for Reading { block, text } in readings {
        if text.is_empty() || text.len() > MAX_PAGE_TEXT || !block.rect.fits(size.0, size.1) {
            continue;
        }
        let text = math::plain(text);
        let [left, top, right, bottom] = block.rect.0;
        let mut inside: Vec<_> = page
            .lines
            .iter()
            .enumerate()
            .filter_map(|(i, (_, rect))| {
                let [x0, y0, x1, y1] = rect;
                let x = (x0 + x1) * 0.5 * size.0 as f32;
                let y = (y0 + y1) * 0.5 * size.1 as f32;
                (x >= left as f32 && x < right as f32 && y >= top as f32 && y < bottom as f32)
                    .then_some(i)
            })
            .collect();
        // Neighbouring blocks can overlap by a line, which then belongs to the
        // first one. Mostly the same lines mean that one region was read twice.
        let found = inside.len();
        inside.retain(|i| !removed.contains(i));
        if inside.len() * 2 < found {
            continue;
        }
        let position = inside.first().copied().unwrap_or_else(|| {
            page.lines
                .iter()
                .position(|(_, rect)| rect[1] * size.1 as f32 >= top as f32)
                .unwrap_or(page.lines.len())
        });
        let (rendered, replace) = match block.kind {
            Kind::Table => {
                let Some(table) = table::parse(&text) else {
                    continue;
                };
                let cmp = numbers::compare(
                    inside.iter().map(|&i| page.lines[i].0.as_str()),
                    table.cells(),
                );
                // A page in letters that the first reader doesn't know has no
                // first reading to compare with.
                if page.unknown_letters {
                    let note = if table.cells().any(|cell| cell.contains(char::is_numeric)) {
                        "No second reading has checked the numbers in this table.\n"
                    } else {
                        ""
                    };
                    let markdown = table.markdown();
                    (format!("[table, read by a model]\n{markdown}{note}"), true)
                } else if cmp.rejected() {
                    ("[Table not used: more than a quarter of the numbers differ from the first reading.]\n".to_owned(), false)
                } else {
                    let (markdown, sign_notice) =
                        lira_sign(table.markdown(), inside.iter().map(|&i| &*page.lines[i].0));
                    let mut rendered = format!("[table, read by a model]\n{markdown}");
                    rendered.push_str(sign_notice);
                    if let Some(notice) = cmp.notice() {
                        rendered.push_str(&notice);
                        rendered.push('\n');
                    }
                    (rendered, true)
                }
            }
            Kind::Text if page.unknown_letters => {
                let mut rendered = String::from(TEXT_MARK);
                for line in text.lines() {
                    rendered.extend(line.chars().filter(|ch| !ch.is_control()));
                    rendered.push('\n');
                }
                (rendered, true)
            }
            _ => continue,
        };
        inserted_bytes += rendered.len();
        if inserted_bytes > MAX_PAGE_TEXT {
            return None;
        }
        at.entry(position).or_default().push(rendered);
        if replace {
            used += 1;
            removed.extend(inside);
        }
    }
    if at.is_empty() {
        return None;
    }
    let mut out = String::new();
    // Paragraphs that follow each other share one mark, with a blank line
    // between them.
    let mut marked = false;
    for i in 0..=page.lines.len() {
        for piece in at.remove(&i).into_iter().flatten() {
            let text = piece.strip_prefix(TEXT_MARK);
            if let Some(text) = text.filter(|_| marked) {
                out.push('\n');
                out.push_str(text);
            } else {
                out.push_str(&piece);
            }
            marked = text.is_some();
        }
        if let Some((line, _)) = page.lines.get(i).filter(|_| !removed.contains(&i)) {
            out.push_str(line);
            out.push('\n');
            marked = false;
        }
    }
    (out.len() <= MAX_PAGE_TEXT).then(|| Joined {
        text: out.trim_end_matches('\n').to_owned(),
        used_all: used == readings.len(),
    })
}

/// PaddleOCR-VL 1.8 writes the Turkish lira sign as the Indian rupee sign. The
/// first reading of the same block decides; without its word the table says so.
fn lira_sign<'a>(
    markdown: String,
    first_reading: impl Iterator<Item = &'a str>,
) -> (String, &'static str) {
    if !markdown.contains('₹') {
        return (markdown, "");
    }
    let (mut lira, mut rupee) = (false, false);
    for line in first_reading {
        lira |= line.contains('₺');
        rupee |= line.contains('₹');
    }
    match (lira, rupee) {
        (true, false) => (markdown.replace('₹', "₺"), ""),
        (false, true) => (markdown, ""),
        _ => (
            markdown,
            "The sign ₹ can also be ₺ on the page: the model mixes them up.\n",
        ),
    }
}

pub fn looks_like_table(page: &SimplePage) -> bool {
    let mut cells: Vec<_> = page.lines.iter().map(|(_, rect)| *rect).collect();
    cells.sort_by(|a, b| a[1].total_cmp(&b[1]));
    for offset in [0.0, 0.5] {
        let mut combinations = HashMap::<_, u32>::new();
        let mut remaining = cells.as_slice();
        while let Some(first) = remaining.first() {
            let y = first[1];
            let tolerance = ((first[3] - y) * 0.35).clamp(0.002, 0.012);
            let num = remaining
                .partition_point(|cell| cell[1] <= y + tolerance)
                .max(1);
            let (row, rest) = remaining.split_at(num);
            remaining = rest;
            if !(3..=MAX_OFFER_COLUMNS).contains(&row.len()) {
                continue;
            }
            let mut cells = row.to_vec();
            cells.sort_by(|a, b| a[0].total_cmp(&b[0]));
            let mut unique = HashSet::new();
            for (i, first) in cells.iter().enumerate() {
                for (j, second) in cells.iter().enumerate().skip(i + 1) {
                    for third in &cells[j + 1..] {
                        if first[2] >= second[0] || second[2] >= third[0] {
                            continue;
                        }
                        for mask in 0..8u8 {
                            let column = |cell: &[f32; 4], bit| {
                                let edge = (mask >> bit) & 1u8;
                                (((cell[2 * edge as usize] * 100.0 + offset).floor() as u16) << 1)
                                    | u16::from(edge)
                            };
                            unique.insert([column(first, 0), column(second, 1), column(third, 2)]);
                        }
                    }
                }
            }
            for key in unique {
                let rows = combinations.entry(key).or_default();
                *rows += 1;
                if *rows >= 4 {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_model::Rect;

    fn join(page: &SimplePage, size: (u32, u32), readings: &[Reading]) -> Option<String> {
        super::join(page, size, readings).map(|joined| joined.text)
    }

    fn line(text: &str, x: f32, y: f32) -> (String, [f32; 4]) {
        (text.into(), [x, y, x + 0.1, y + 0.025])
    }

    #[test]
    fn page_model_join_replaces_only_the_bill_block_and_warns_about_a_changed_total() {
        let page = SimplePage {
            turns: 0,
            unknown_letters: false,
            lines: vec![
                line("Başlık", 0.1, 0.05),
                line("Rechnung 37", 0.1, 0.15),
                line("Malzeme 1.240,00", 0.1, 0.25),
                line("Versand 4,25", 0.1, 0.35),
                line("Toplam 1.244,25", 0.1, 0.45),
                line("Thank you", 0.1, 0.8),
            ],
        };
        let block = Block {
            kind: Kind::Table,
            rect: Rect([0, 100, 1000, 550]),
            order: 0,
            score: 0.9,
        };
        let changed = "<table><tr><th>Line</th><th>Amount</th></tr><tr><td>Invoice</td><td>37</td></tr><tr><td>Materials</td><td>1,210.00</td></tr><tr><td>Shipping</td><td>4.25</td></tr><tr><td>Total</td><td>1,244.25</td></tr></table>";
        let result = join(
            &page,
            (1000, 1000),
            &[Reading {
                block,
                text: changed.into(),
            }],
        )
        .unwrap();
        assert!(result.starts_with("Başlık\n[table, read by a model]\n| Line | Amount |\n"));
        assert!(result.ends_with(
            "Numbers that the first reading saw differently: 1.240,00 / 1,210.00\nThank you"
        ));
        let result = join(
            &page,
            (1000, 1000),
            &[Reading {
                block,
                text: changed.replace("4.25", "7.25"),
            }],
        )
        .unwrap();
        assert!(!result.contains("| Line | Amount |"));
        assert!(result.contains("more than a quarter"));
        assert!(result.contains("Rechnung 37\nMalzeme 1.240,00\nVersand 4,25"));
        assert!(join(&page, (1000, 1000), &[]).is_none());
    }

    #[test]
    fn page_model_join_keeps_both_tables_when_their_blocks_share_a_line() {
        let page = SimplePage {
            turns: 0,
            unknown_letters: false,
            lines: vec![
                line("Due", 0.1, 0.1),
                line("02.11.2025", 0.3, 0.1),
                line("Material 888,00", 0.1, 0.2),
                line("Total 3.025,84", 0.1, 0.3),
            ],
        };
        let block = |top, bottom, order| Block {
            kind: Kind::Table,
            rect: Rect([0, top, 1000, bottom]),
            order,
            score: 0.9,
        };
        let reading = |block, text: &str| Reading {
            block,
            text: text.into(),
        };
        let due = "<table><tr><td>Due</td><td>02.11.2025</td></tr></table>";
        let bill = "<table><tr><td>Material</td><td>888,00</td></tr><tr><td>Total</td><td>3.025,84</td></tr></table>";
        let readings = [
            reading(block(50, 150, 0), due),
            // Starts in the middle of the line above it.
            reading(block(105, 400, 1), bill),
            reading(block(160, 400, 2), bill),
        ];
        assert_eq!(
            join(&page, (1000, 1000), &readings).unwrap(),
            "[table, read by a model]\n| Due | 02.11.2025 |\n| --- | --- |\n\
             [table, read by a model]\n| Material | 888,00 |\n| --- | --- |\n| Total | 3.025,84 |"
        );
    }

    #[test]
    fn page_model_offer_needs_four_rows_of_three_aligned_boxes() {
        let mut page = SimplePage {
            turns: 0,
            unknown_letters: false,
            lines: Vec::new(),
        };
        for row in 0..4 {
            let y = row as f32 * 0.05;
            for x in [0.1, 0.35, 0.7] {
                page.lines.push(line("ABC", x, y));
            }
        }
        assert!(looks_like_table(&page));
        page.lines.pop();
        assert!(!looks_like_table(&page));
    }

    #[test]
    fn page_model_lira_sign_follows_the_first_reading() {
        for (first, sign, notice) in [
            ("Toplam 1.240,00 ₺", "₺", false),
            ("Total 1.240,00 ₹", "₹", false),
            ("Toplam 1.240,00 t", "₹", true),
        ] {
            let page = SimplePage {
                turns: 0,
                unknown_letters: false,
                lines: vec![(first.into(), [0.1, 0.1, 0.8, 0.8])],
            };
            let block = Block {
                kind: Kind::Table,
                rect: Rect([0, 0, 10, 10]),
                order: 0,
                score: 0.9,
            };
            let text = "<table><tr><td>Toplam</td><td>1.240,00 ₹</td></tr></table>".into();
            let joined = join(&page, (10, 10), &[Reading { block, text }]).unwrap();
            assert!(joined.contains(&format!("1.240,00 {sign}")), "{joined}");
            assert_eq!(joined.contains("mixes them up"), notice, "{joined}");
        }
    }

    #[test]
    fn page_model_table_in_unknown_letters_is_used_and_says_that_nobody_compared_it() {
        let page = SimplePage {
            turns: 0,
            unknown_letters: true,
            lines: Vec::new(),
        };
        let block = Block {
            kind: Kind::Table,
            rect: Rect([0, 0, 10, 10]),
            order: 0,
            score: 0.9,
        };
        let text = "<table><tr><td>Σύνολο</td><td>1.244,25 €</td></tr></table>".into();
        let joined = super::join(&page, (10, 10), &[Reading { block, text }]).unwrap();
        assert!(joined.used_all);
        assert_eq!(
            joined.text,
            "[table, read by a model]\n| Σύνολο | 1.244,25 € |\n| --- | --- |\n\
             No second reading has checked the numbers in this table."
        );
    }

    #[test]
    fn page_model_text_keeps_literal_punctuation_and_drops_controls() {
        let page = SimplePage {
            turns: 0,
            unknown_letters: true,
            lines: Vec::new(),
        };
        let block = Block {
            kind: Kind::Text,
            rect: Rect([0, 0, 10, 10]),
            order: 0,
            score: 1.0,
        };
        let joined = join(
            &page,
            (10, 10),
            &[Reading {
                block,
                text: "λέξη_&[<\u{7}|\\]\nтекст".into(),
            }],
        );
        assert_eq!(
            joined.as_deref(),
            Some("[text, read by a model]\nλέξη_&[<|\\]\nтекст")
        );
    }

    #[test]
    fn page_model_paragraphs_in_a_row_share_one_mark() {
        let page = SimplePage {
            turns: 0,
            unknown_letters: true,
            lines: vec![line("SEAL 7", 0.1, 0.55)],
        };
        let reading = |kind, top, text: &str| Reading {
            block: Block {
                kind,
                rect: Rect([0, top, 100, top + 10]),
                order: 0,
                score: 1.0,
            },
            text: text.into(),
        };
        let joined = join(
            &page,
            (100, 100),
            &[
                reading(Kind::Text, 10, "Αγαπητή Ελένη,"),
                reading(Kind::Text, 30, "σας ευχαριστώ."),
                reading(Kind::Text, 70, "Με τιμή"),
            ],
        );
        assert_eq!(
            joined.as_deref(),
            Some(
                "[text, read by a model]\nΑγαπητή Ελένη,\n\nσας ευχαριστώ.\nSEAL 7\n\
                 [text, read by a model]\nΜε τιμή"
            )
        );
    }
}
