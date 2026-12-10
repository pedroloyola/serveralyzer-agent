//! `gen-vectors [--check] [DIR]`: writes the golden vectors into DIR (default `vectors`), or,
//! with `--check`, fails if DIR differs from what this tool generates (a stale, missing or
//! extra file).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::{env, fs};

fn main() -> ExitCode {
    let mut check = false;
    let mut dir = PathBuf::from("vectors");
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--check" => check = true,
            a if a.starts_with('-') => {
                eprintln!("usage: gen-vectors [--check] [DIR]");
                return ExitCode::from(2);
            }
            a => dir = PathBuf::from(a),
        }
    }
    let files = gen_vectors::files();
    let result = if check {
        run_check(&dir, &files)
    } else {
        run_write(&dir, &files)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_write(dir: &PathBuf, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let wanted: BTreeSet<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    for name in existing(dir)? {
        if !wanted.contains(name.as_str()) {
            fs::remove_file(dir.join(&name)).map_err(|e| format!("{name}: {e}"))?;
        }
    }
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).map_err(|e| format!("{name}: {e}"))?;
    }
    println!("wrote {} files to {}", files.len(), dir.display());
    Ok(())
}

fn run_check(dir: &PathBuf, files: &[(String, Vec<u8>)]) -> Result<(), String> {
    let mut problems = Vec::new();
    let wanted: BTreeSet<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
    for name in existing(dir)? {
        if !wanted.contains(name.as_str()) {
            problems.push(format!("extra: {name}"));
        }
    }
    for (name, bytes) in files {
        match fs::read(dir.join(name)) {
            Ok(on_disk) if on_disk == *bytes => {}
            Ok(_) => problems.push(format!("stale: {name}")),
            Err(_) => problems.push(format!("missing: {name}")),
        }
    }
    if problems.is_empty() {
        println!("{} files in {} are up to date", files.len(), dir.display());
        Ok(())
    } else {
        problems.push("run `cargo run -p gen-vectors` and commit vectors/".to_owned());
        Err(problems.join("\n"))
    }
}

fn existing(dir: &PathBuf) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}
