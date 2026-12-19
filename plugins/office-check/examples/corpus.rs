//! Runs the check over a list of files (one path per line) and prints one
//! tab-separated line each: opens, estimated pages, problem count, first
//! problem. For measuring the check against Excel and Word.
fn main() {
    let list = std::env::args().nth(1).expect("list file");
    let text = std::fs::read_to_string(list).expect("read list");
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let line = line.trim_start_matches('\u{feff}');
        let t = std::time::Instant::now();
        match office_check::check(std::path::Path::new(line), &Default::default()) {
            Ok(r) => {
                let pages = r
                    .pages
                    .as_ref()
                    .map(|p| p.estimate.to_string())
                    .unwrap_or("-".into());
                let errs: usize = r
                    .formulas
                    .as_ref()
                    .map(|f| f.error_cells.values().sum())
                    .unwrap_or(0);
                let first: Vec<String> = r
                    .problems
                    .iter()
                    .take(3)
                    .map(|p| format!("[{:?}] {} :: {}", p.severity, p.place, p.what))
                    .collect();
                println!(
                    "{}\t{}\t{}\t{}\t{}ms\t{}\t{}",
                    r.opens,
                    pages,
                    r.problems.len() + r.more_problems,
                    errs,
                    t.elapsed().as_millis(),
                    line,
                    first.join(" | ")
                );
            }
            Err(e) => println!("ERR\t-\t-\t-\t-\t{line}\t{e}"),
        }
    }
}
