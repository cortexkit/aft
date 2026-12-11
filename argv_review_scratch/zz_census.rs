use std::path::Path;

use aft_shell::bash_permissions::scan::scan_with_project_root;

fn main() {
    let rows = std::env::var("CENSUS_IN").unwrap();
    let output = std::env::var("CENSUS_OUT").unwrap();
    let project = Path::new("/workspace/project");
    let rows = std::fs::read_to_string(rows).unwrap();
    let mut report = String::new();
    let mut count = 0;
    for row in rows.lines() {
        let row: serde_json::Value = serde_json::from_str(row).unwrap();
        let id = row["id"].as_str().unwrap();
        let command = row["command"].as_str().unwrap();
        let asks = scan_with_project_root(command, project, project);
        report.push_str(&format!("{id}\t{}\n", serde_json::to_string(&asks).unwrap()));
        count += 1;
    }
    assert_eq!(count, 707);
    std::fs::write(output, report).unwrap();
    println!("census rows={count}");
}
