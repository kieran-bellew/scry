use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    emit_git_describe();

    let syntax_directory = Path::new("assets/syntaxes");
    println!("cargo:rerun-if-changed={}", syntax_directory.display());

    let syntax_files = collect_syntax_files(syntax_directory)
        .unwrap_or_else(|error| panic!("failed to scan {}: {error}", syntax_directory.display()));

    for syntax_file in &syntax_files {
        println!("cargo:rerun-if-changed={}", syntax_file.display());
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let output_path = out_dir.join("bundled_syntaxes.rs");
    write_bundled_syntaxes(&output_path, &syntax_files)
        .unwrap_or_else(|error| panic!("failed to write {}: {error}", output_path.display()));
}

/// Emits the `SCRY_GIT_DESCRIBE` compile-time env var, set to the output of
/// `git describe --always --dirty`. Downstream code (e.g. clap `--version`)
/// reads it via `env!("SCRY_GIT_DESCRIBE")`.
///
/// Falls back to an empty string when git is absent, the build happens outside
/// a git checkout (e.g. a vendored crate or release tarball), or the command
/// otherwise fails — callers treat empty as "unknown" and omit it.
fn emit_git_describe() {
    // Rebuild when HEAD moves so the embedded hash stays current.
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs");
    // Allow overriding/forcing a value (useful in CI/packaging environments).
    println!("cargo:rerun-if-env-changed=SCRY_GIT_DESCRIBE");

    if let Ok(forced) = env::var("SCRY_GIT_DESCRIBE") {
        println!("cargo:rustc-env=SCRY_GIT_DESCRIBE={forced}");
        return;
    }

    let describe = Command::new("git")
        .args(["describe", "--always", "--dirty"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();

    println!("cargo:rustc-env=SCRY_GIT_DESCRIBE={describe}");
}

fn collect_syntax_files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];

    while let Some(current_directory) = pending.pop() {
        for entry in fs::read_dir(&current_directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;

            if file_type.is_dir() {
                pending.push(path);
                continue;
            }

            if file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "sublime-syntax")
            {
                files.push(path);
            }
        }
    }

    files.sort();
    Ok(files)
}

fn write_bundled_syntaxes(output_path: &Path, syntax_files: &[PathBuf]) -> io::Result<()> {
    let mut contents = String::from("const BUNDLED_SYNTAXES: &[(&str, &str)] = &[\n");

    for syntax_file in syntax_files {
        let file_name = syntax_file
            .file_name()
            .and_then(|name| name.to_str())
            .expect("syntax file name should be valid UTF-8");
        let relative_path = syntax_file.to_string_lossy().replace('\\', "/");

        contents.push_str(&format!(
            "    ({file_name:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/{relative_path}\"))),\n"
        ));
    }

    contents.push_str("];\n");
    fs::write(output_path, contents)
}
