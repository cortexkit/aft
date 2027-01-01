use std::path::Path;
use std::time::Instant;

use aft_parse::parser::FileParser;

fn main() {
    let languages = [
        ("rs", "fn parse_record(n: usize) -> usize { let mut total = 0; for x in 0..n { total += x; } total }\n"),
        ("ts", "const readRecord = (record: ReadonlyArray<number>) => record.map((n) => n * 2).filter((n) => n > 3);\n"),
        ("py", "def read_record(records):\n    result = []\n    for value in records:\n        if value > 3:\n            result.append(value * 2)\n    return result\n"),
        ("cpp", "namespace fixture { template<class T> T add(T n) { T total = 0; for (T x = 0; x < n; ++x) { total += x; } return total; } }\n"),
    ];
    for (extension, part) in languages {
        let filename = format!("fixture.{extension}");
        let path = Path::new(&filename);
        for kib in [64, 128, 256, 512, 1024, 2048] {
            let source = part.repeat(kib * 1024 / part.len());
            let mut times = Vec::new();
            for _ in 0..3 {
                let mut parser = FileParser::new();
                let start = Instant::now();
                let (tree, _) = parser.parse_source_text(path, &source).unwrap();
                assert!(!tree.root_node().has_error(), "{extension}");
                times.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            times.sort_by(f64::total_cmp);
            println!(
                "{extension} {kib:4} KiB: median {:.1} ms, max {:.1} ms",
                times[1], times[2]
            );
        }
    }
}
