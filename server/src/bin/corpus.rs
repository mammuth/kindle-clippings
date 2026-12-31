//! Runs the parser over many "My Clippings.txt" files, to compare parser versions and to find
//! formats it doesn't understand. Usage: corpus DIR [--formats]
//!
//! Prints one line per file: name, books, clippings, sections without position, and a digest of
//! everything parsed. `--formats` instead lists the shapes of the position lines which were not
//! understood, most frequent first. Never prints titles or clippings.

#[path = "../parser.rs"]
#[allow(dead_code)]
mod parser;

use md5::{Digest, Md5};
use parser::Skipped;
use std::collections::HashMap;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().ok_or_else(|| anyhow::anyhow!("usage: corpus DIR [--formats]"))?;
    let formats = args.next().is_some_and(|arg| arg == "--formats");

    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "txt"))
        .collect();
    files.sort();

    // Shape of the line: number of sections and files
    let mut unknown: HashMap<String, (usize, usize)> = HashMap::new();
    for file in &files {
        let text = parser::decode(&std::fs::read(file)?);
        let mut in_file: HashMap<String, usize> = HashMap::new();
        for section in parser::sections(&text) {
            if let Err(Skipped::NoPosition(line)) = section {
                *in_file.entry(shape(&line)).or_default() += 1;
            }
        }
        if !formats {
            let books = parser::kindle(&text);
            let mut digest = Md5::new();
            for (title, clippings) in &books {
                for part in std::iter::once(title).chain(clippings) {
                    digest.update(part);
                    digest.update([0]);
                }
            }
            let digest: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
            println!(
                "{}\t{}\t{}\t{}\t{digest}",
                file.file_name().unwrap_or_default().display(),
                books.len(),
                books.iter().map(|(_, clippings)| clippings.len()).sum::<usize>(),
                in_file.values().sum::<usize>(),
            );
        }
        for (shape, sections) in in_file {
            let total = unknown.entry(shape).or_default();
            total.0 += sections;
            total.1 += 1;
        }
    }
    if formats {
        let mut unknown: Vec<_> = unknown.into_iter().collect();
        unknown.sort_by_key(|(_, (sections, _))| std::cmp::Reverse(*sections));
        for (shape, (sections, files)) in unknown {
            println!("{sections}\t{files}\t{shape}");
        }
    }
    Ok(())
}

/// Digits become 0, and everything after the first separator is cut, that is where dates start.
/// Lines not starting with "-" are not position lines but could be somebody's text.
fn shape(line: &str) -> String {
    if !line.starts_with('-') {
        return "(not a position line)".into();
    }
    let line = line.split('|').next().unwrap_or(line);
    let mut shape = String::new();
    for c in line.trim().chars().take(80) {
        match c {
            c if c.is_numeric() && shape.ends_with('0') => {}
            c if c.is_numeric() => shape.push('0'),
            c => shape.push(c),
        }
    }
    shape
}
