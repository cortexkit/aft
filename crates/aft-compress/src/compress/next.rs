use crate::compress::generic::{dedup_consecutive, middle_truncate, strip_ansi};
use crate::compress::{CompressionResult, Compressor};

const MAX_LINES: usize = 500;

pub struct NextCompressor;

impl Compressor for NextCompressor {
    fn matches(&self, command: &str) -> bool {
        let tokens: Vec<String> = command_tokens(command).collect();
        tokens.iter().any(|token| token == "next") && tokens.iter().any(|token| token == "build")
    }

    fn compress_with_exit_code(
        &self,
        _command: &str,
        output: &str,
        _exit_code: Option<i64>,
    ) -> CompressionResult {
        compress_next(output)
    }
}

fn compress_next(output: &str) -> CompressionResult {
    let stripped = strip_ansi(output);
    if has_build_error(&stripped) {
        return finish(&error_block(&stripped));
    }

    // Drop only the lines known to be progress. Warnings are printed among
    // them, before the route table, and a build that exits 0 can have some.
    finish(&drop_noise(&stripped))
}

fn command_tokens(command: &str) -> impl Iterator<Item = String> + '_ {
    command
        .split_whitespace()
        .map(|token| token.trim_matches(|ch| matches!(ch, '\'' | '"')))
        .map(|token| {
            token
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(token)
                .trim_end_matches(".cmd")
                .to_string()
        })
}

fn has_build_error(output: &str) -> bool {
    output.contains("Failed to compile")
        || output.contains("Type error:")
        || output.contains("SyntaxError:")
        || output
            .lines()
            .any(|line| line.trim_start().starts_with("Error:"))
}

fn error_block(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let start = lines
        .iter()
        .position(|line| is_error_line(line.trim_start()))
        .unwrap_or(0);
    lines[start..].join("\n")
}

fn is_error_line(trimmed: &str) -> bool {
    trimmed.contains("Failed to compile")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("Type error:")
        || trimmed.starts_with("SyntaxError:")
}

/// `output` without progress lines and the telemetry notice, and without the
/// runs of blank lines they leave behind.
fn drop_noise(output: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in output.lines() {
        let blank = line.trim().is_empty();
        let after_blank = kept.last().is_none_or(|last| last.trim().is_empty());
        if !is_noise_line(line.trim()) && !(blank && after_blank) {
            kept.push(line);
        }
    }
    kept.join("\n").trim_end().to_string()
}

fn is_noise_line(trimmed: &str) -> bool {
    [
        "Attention: Next.js now collects",
        "This information is used to shape Next.js",
        "You can learn more, including how to opt-out",
        "https://nextjs.org/telemetry",
        "Learn more:",
        "▲ Next.js",
        "✓ ",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
        || (trimmed.ends_with("...")
            && [
                "Creating an optimized production build",
                "Linting and checking validity of types",
                "Collecting page data",
                "Collecting build traces",
                "Generating static pages",
                "Finalizing page optimization",
            ]
            .iter()
            .any(|prefix| trimmed.starts_with(prefix)))
}

fn finish(input: &str) -> CompressionResult {
    let deduped = dedup_consecutive(input);
    middle_truncate(&deduped, 64 * 1024, 32 * 1024, 32 * 1024)
        .map_text(|text| crate::compress::line_cut::cap_text_head_tail(text, MAX_LINES))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_success_output() -> &'static str {
        r#"Attention: Next.js now collects completely anonymous telemetry...

▲ Next.js 15.2.0

   Creating an optimized production build ...
 ✓ Compiled successfully
 ✓ Linting and checking validity of types
 ✓ Collecting page data
 ✓ Generating static pages (12/12)
 ✓ Collecting build traces
 ✓ Finalizing page optimization

Route (app)                              Size     First Load JS
┌ ○ /                                    142 B          85.5 kB
├ ○ /_not-found                          885 B          82.5 kB
├ ○ /about                               142 B          85.5 kB
├ ƒ /api/health                          0 B                0 B
└ ƒ /dashboard                           1.2 kB         92.0 kB
+ First Load JS shared by all                            82.4 kB
  ├ chunks/2117-abc.js                   29.6 kB
  └ other shared chunks (total)          52.7 kB

○  (Static)   prerendered as static content
ƒ  (Dynamic)  server-rendered on demand
"#
    }

    #[test]
    fn matches_next_build_token_anywhere_and_rejects_substrings() {
        let compressor = NextCompressor;
        assert!(compressor.matches("next build"));
        assert!(compressor.matches("npx next build"));
        assert!(compressor.matches("pnpm exec next build"));
        assert!(compressor.matches("bun run next build"));
        assert!(compressor.matches("./node_modules/.bin/next build"));
        assert!(!compressor.matches("next dev"));
        assert!(!compressor.matches("next-i18n-router build"));
        assert!(!compressor.matches("pingnext build"));
    }

    #[test]
    fn happy_path_drops_noise_and_preserves_route_table() {
        let compressed = compress_next(sample_success_output());

        assert!(compressed.starts_with("Route (app)"));
        assert!(compressed.contains("└ ƒ /dashboard"));
        assert!(compressed.contains("+ First Load JS shared by all"));
        assert!(compressed.contains("○  (Static)"));
        assert!(compressed.contains("ƒ  (Dynamic)"));
        assert!(!compressed.contains("telemetry"));
        assert!(!compressed.contains("Next.js 15.2.0"));
        assert!(!compressed.contains("Compiled successfully"));
    }

    #[test]
    fn warnings_and_unknown_lines_stay_beside_the_route_table() {
        let output = sample_success_output()
            .replace(
                " ✓ Compiled successfully\n",
                " ⚠ Compiled with warnings\n\n./src/a.ts\nAttempted import error: 'x' is not exported from './b'.\n\n   Linting and checking validity of types ...\n",
            )
            + "\nsitemap: 12 pages\n";
        let compressed = compress_next(&output);

        assert!(
            compressed.starts_with(
                " ⚠ Compiled with warnings\n\n./src/a.ts\nAttempted import error: 'x' is not exported from './b'.\n\nRoute (app)"
            ),
            "{compressed}"
        );
        assert!(
            compressed.ends_with("server-rendered on demand\n\nsitemap: 12 pages"),
            "{compressed}"
        );
    }

    #[test]
    fn failure_path_preserves_error_block_verbatim() {
        let error_block = r#"Failed to compile.

./app/page.tsx:10:7
Type error: Type 'string' is not assignable to type 'number'.

   8 | export default function Page() {
   9 |   const count: number = 1;
> 10 |   const bad: number = "oops";
     |       ^
  11 |   return <main>{bad}</main>;
"#;
        let output = format!(
            "Attention: Next.js now collects completely anonymous telemetry...\n▲ Next.js 15.2.0\n ✓ Compiled successfully\n{error_block}"
        );

        let compressed = compress_next(&output);

        assert_eq!(compressed, error_block.trim_end());
        assert!(compressed.contains("Type error:"));
        assert!(!compressed.contains("Route (app)"));
    }

    #[test]
    fn large_route_table_compresses_below_half_and_keeps_markers() {
        let mut output = String::from(
            "Attention: Next.js now collects completely anonymous telemetry...\n▲ Next.js 15.2.0\n   Creating an optimized production build ...\n",
        );
        for index in 0..400 {
            output.push_str(&format!(" ✓ Progress step {index}\n"));
        }
        output.push_str("\nRoute (app)                              Size     First Load JS\n");
        output.push_str("┌ ○ /                                    142 B          85.5 kB\n");
        for index in 0..120 {
            output.push_str(&format!("├ ○ /page-{index:<30} 142 B          85.5 kB\n"));
        }
        output.push_str("└ ƒ /dashboard                           1.2 kB         92.0 kB\n");
        output.push_str("+ First Load JS shared by all                            82.4 kB\n  ├ chunks/2117-abc.js                   29.6 kB\n  └ other shared chunks (total)          52.7 kB\n\n○  (Static)   prerendered as static content\nƒ  (Dynamic)  server-rendered on demand\n");

        let compressed = compress_next(&output);

        assert!(compressed.len() < output.len() / 2);
        assert!(compressed.contains("Route (app)"));
        assert!(compressed.contains("/dashboard"));
        assert!(compressed.contains("ƒ  (Dynamic)"));
        assert!(!compressed.contains("Progress step"));
    }

    #[test]
    fn syntax_error_preserves_error_instead_of_extracting_table() {
        let output = r#"▲ Next.js 15.2.0
SyntaxError: Unexpected token '<'
    at app/page.tsx:1:1

Route (app)                              Size     First Load JS
┌ ○ /                                    142 B          85.5 kB
"#;

        let compressed = compress_next(output);

        assert!(compressed.starts_with("SyntaxError: Unexpected token '<'"));
        assert!(compressed.contains("at app/page.tsx:1:1"));
        assert!(compressed.contains("Route (app)"));
    }
}
