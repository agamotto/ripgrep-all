use anyhow::Result;
use rga::adapters::custom::map_exe_error;
use rga::adapters::*;
use rga::config::{RgaConfig, split_args};
use rga::matching::*;
use rga::print_dur;
use ripgrep_all as rga;
use structopt::StructOpt;

use schemars::schema_for;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

fn list_adapters(args: RgaConfig) -> Result<()> {
    let (enabled_adapters, disabled_adapters) = get_all_adapters(args.custom_adapters);

    println!("Adapters:\n");
    let print = |adapter: std::sync::Arc<dyn FileAdapter>| {
        let meta = adapter.metadata();
        let matchers = meta
            .fast_matchers
            .iter()
            .map(|m| match m {
                FastFileMatcher::FileExtension(ext) => format!(".{ext}"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let slow_matchers = meta
            .slow_matchers
            .as_ref()
            .unwrap_or(&vec![])
            .iter()
            .filter_map(|m| match m {
                FileMatcher::MimeType(x) => Some(x.to_string()),
                FileMatcher::Fast(_) => None,
            })
            .collect::<Vec<_>>()
            .join(", ");
        print!(
            " - **{name}**\n     {desc}  \n     Extensions: {matchers}  \n     Mime Types: {mime}  \n",
            name = meta.name,
            desc = meta.description.replace('\n', "\n     "),
            matchers = matchers,
            mime = slow_matchers,
        );
        println!();
    };
    for adapter in enabled_adapters {
        print(adapter)
    }
    println!(
        "The following adapters are disabled by default, and can be enabled using '--rga-adapters=+foo,bar':\n"
    );
    for adapter in disabled_adapters {
        print(adapter)
    }
    Ok(())
}
fn main() -> anyhow::Result<()> {
    // set debugging as early as possible
    if std::env::args().any(|e| e == "--debug") {
        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var("RUST_LOG", "debug") };
    }

    env_logger::init();

    let (config, mut passthrough_args) = split_args(false)?;

    if config.print_config_schema {
        println!("{}", serde_json::to_string_pretty(&schema_for!(RgaConfig))?);
        return Ok(());
    }
    if config.list_adapters {
        return list_adapters(config);
    }
    if let Some(path) = config.fzf_path {
        if path == "_" {
            // fzf found no result, ignore everything and return
            println!("[no file found]");
            return Ok(());
        }
        passthrough_args.push(std::ffi::OsString::from(&path[1..]));
    }

    if passthrough_args.is_empty() {
        // rg would show help. Show own help instead.
        RgaConfig::clap().print_help()?;
        println!();
        return Ok(());
    }

    let adapters = get_adapters_filtered(config.custom_adapters.clone(), &config.adapters)?;

    let pre_glob = if !config.accurate {
        let extensions = adapters
            .iter()
            .flat_map(|a| &a.metadata().fast_matchers)
            .flat_map(|m| match m {
                FastFileMatcher::FileExtension(ext) => vec![ext.clone(), ext.to_ascii_uppercase()],
            })
            .collect::<Vec<_>>()
            .join(",");
        format!("*.{{{extensions}}}")
    } else {
        "*".to_owned()
    };

    add_exe_to_path()?;

    let exe = std::env::current_exe().expect("Could not get executable location");
    let preproc_exe = exe.with_file_name("rga-preproc");

    let before = Instant::now();

    let is_json = passthrough_args.iter().any(|a| a == "--json");

    let has_line_number = passthrough_args.iter().any(|a| a == "--line-number" || a == "-n");

    let mut cmd = Command::new("rg");
    cmd.arg("--smart-case")
        .arg("--no-line-number")
        .arg("--pre")
        .arg(preproc_exe)
        .arg("--pre-glob")
        .arg(pre_glob)
        .args(&passthrough_args);

    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::inherit());

    log::debug!("rg command to run: {:?}", cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| map_exe_error(e, "rg", "Please make sure you have ripgrep installed."))?;

    // rga-preproc unconditionally injects `\x1f{lineno}:` markers per inner-file
    // line whenever the postproc adapter is enabled (default). We must always
    // run the cleanup pass to strip/rewrite them, otherwise `.pdf` / `.docx` /
    // single-file searches that go through rga-preproc would leak raw 0x1f
    // bytes to stdout. Lines without markers (plain files not handled by any
    // adapter) pass through unchanged.
    let rg_stdout = child.stdout.take().expect("rg stdout should be captured");
    let mut reader = BufReader::new(rg_stdout);
    let stdout = std::io::stdout();
    let mut writer = BufWriter::new(stdout.lock());

    let mut buf = Vec::<u8>::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.contains(&0x1f) || (is_json && buf.windows(6).any(|w| w == b"\\u001f")) {
            let line = String::from_utf8_lossy(&buf);
            let processed = if is_json {
                process_json_line(&line)
            } else {
                process_text_line(&line, has_line_number)
            };
            writer.write_all(processed.as_bytes())?;
        } else {
            writer.write_all(&buf)?;
        }
    }
    writer.flush()?;

    let result = child.wait()?;

    log::debug!("running rg took {}", print_dur(before));
    if !result.success() {
        std::process::exit(result.code().unwrap_or(1));
    }
    Ok(())
}

/// add the directory that contains `rga` to PATH, so rga-preproc can find pandoc etc (if we are on Windows where we include dependent binaries)
fn add_exe_to_path() -> Result<()> {
    use std::env;
    let mut exe = env::current_exe().expect("Could not get executable location");
    // let preproc_exe = exe.with_file_name("rga-preproc");
    exe.pop(); // dirname

    let path = env::var_os("PATH").unwrap_or_default();
    let paths = env::split_paths(&path).collect::<Vec<_>>();
    // prepend: prefer bundled versions to system-installed versions of binaries
    // solves https://github.com/phiresky/ripgrep-all/issues/32
    // may be somewhat of a security issue if rga binary is in installed in unprivileged locations
    let paths = [&[exe.to_owned(), exe.join("lib")], &paths[..]].concat();
    let new_path = env::join_paths(paths)?;
    // TODO: Audit that the environment access only happens in single-threaded code.
    unsafe { env::set_var("PATH", new_path) };
    Ok(())
}

fn process_text_line(line: &str, has_line_number: bool) -> String {
    let marker_pos = match line.find('\x1f') {
        Some(p) => p,
        None => return line.to_string(),
    };

    let after_marker = &line[marker_pos + 1..];
    let colon_pos = match after_marker.find(':') {
        Some(p) => p,
        None => return line.to_string(),
    };

    let our_lineno = &after_marker[..colon_pos];
    let before_marker = &line[..marker_pos];
    let content = &after_marker[colon_pos + 1..];

    if has_line_number {
        // rg emitted its own (wrong, cumulative) lineno somewhere in
        // before_marker. Replace the first digit-span between two separators
        // with our inner-file lineno. Falls back to inserting our_lineno if no
        // rg lineno span is found.
        let fixed = replace_rg_lineno(before_marker, our_lineno);
        format!("{fixed}{content}")
    } else {
        // user didn't ask for line numbers; just strip the marker
        format!("{before_marker}{content}")
    }
}

/// Replace the first all-digit span between two separators (`:` or `-`) in
/// `before_marker` with `our_lineno`. This locates ripgrep's emitted line
/// number (which counts cumulative preproc output lines and is wrong for
/// archive-internal files) and swaps it for the correct inner-file line number.
///
/// Handles both `path:lineno:` (matches) and `path-lineno-` (context lines)
/// separators. Windows drive-letter colons and ports in URL-like paths are
/// skipped because the span after them is not all digits or not bounded by
/// separators on both sides.
fn replace_rg_lineno(before_marker: &str, our_lineno: &str) -> String {
    let bytes = before_marker.as_bytes();
    let mut prev_sep: Option<usize> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' || b == b'-' {
            if let Some(start) = prev_sep {
                let span = &before_marker[start + 1..i];
                if !span.is_empty() && span.bytes().all(|c| c.is_ascii_digit()) {
                    return format!(
                        "{}{}{}",
                        &before_marker[..start + 1],
                        our_lineno,
                        &before_marker[i..]
                    );
                }
            }
            prev_sep = Some(i);
        }
    }
    // no rg lineno slot found; insert our_lineno before the content
    format!("{before_marker}{our_lineno}:")
}

fn process_json_line(line: &str) -> String {
    let marker_sig = "\\u001f";
    let marker_sig_pos = match line.find(marker_sig) {
        Some(p) => p,
        None => return line.to_string(),
    };

    let after_marker = &line[marker_sig_pos + marker_sig.len()..];
    let colon_pos = match after_marker.find(':') {
        Some(p) => p,
        None => return line.to_string(),
    };

    let our_lineno = &after_marker[..colon_pos];
    let stripped_bytes = 2 + our_lineno.len(); // \x1f (1 byte) + lineno + colon (1 byte)
    let strip_target = format!("{}{}:", marker_sig, our_lineno);

    let mut result = line.replace(&strip_target, "");

    let line_number_patterns = ["\"line_number\":null,", "\"line_number\":null}", "\"line_number\":null "];
    let mut replaced = false;
    for pat in line_number_patterns {
        if result.contains(pat) {
            let replacement_for_pat = if pat.ends_with('}') {
                format!("\"line_number\":{}}}", our_lineno)
            } else if pat.ends_with(',') {
                format!("\"line_number\":{},", our_lineno)
            } else {
                format!("\"line_number\":{} ", our_lineno)
            };
            result = result.replace(pat, &replacement_for_pat);
            replaced = true;
            break;
        }
    }

    if !replaced {
        let ln_num_pattern = "\"line_number\":";
        if let Some(pos) = result.find(ln_num_pattern) {
            let val_start = pos + ln_num_pattern.len();
            let val_end = result[val_start..]
                .find(|c: char| !c.is_ascii_digit())
                .map_or(val_start, |p_off| val_start + p_off);
            if val_end > val_start {
                result.replace_range(pos..val_end, &format!("\"line_number\":{}", our_lineno));
            }
        }
    }

    let mut search_start = 0;
    let submatch_sigs = ["\"start\":", "\"end\":"];
    loop {
        let mut next_pos = result.len();
        let mut found_sig = "";
        let mut found_val_start = 0;
        for sig in &submatch_sigs {
            if let Some(p) = result[search_start..].find(sig) {
                let abs_pos = search_start + p;
                let val_start = abs_pos + sig.len();
                let val_end = result[val_start..]
                    .find(|c: char| !c.is_ascii_digit())
                    .map_or(val_start, |p_off| val_start + p_off);
                if val_end > val_start && abs_pos < next_pos {
                    next_pos = abs_pos;
                    found_sig = sig;
                    found_val_start = val_start;
                }
            }
        }
        if found_sig.is_empty() {
            break;
        }
        let val_end = result[found_val_start..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(found_val_start, |p| found_val_start + p);
        if let Ok(val) = result[found_val_start..val_end].parse::<i64>() {
            let new_val = (val - stripped_bytes as i64).max(0);
            result.replace_range(found_val_start..val_end, &new_val.to_string());
            search_start = found_val_start + new_val.to_string().len();
        } else {
            search_start = val_end;
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_line_no_marker_passes_through() {
        let line = "archive.zip:hello world\n";
        assert_eq!(process_text_line(line, false), line);
        assert_eq!(process_text_line(line, true), line);
    }

    #[test]
    fn text_line_strip_when_no_line_number() {
        // rga-preproc added `inner.txt:\x1f1:hello`; user did not pass -n.
        // rg prepends `archive.zip:`. Marker should be stripped entirely.
        let line = "archive.zip:inner.txt:\x1f1:hello world\n";
        let out = process_text_line(line, false);
        assert_eq!(out, "archive.zip:inner.txt:hello world\n");
    }

    #[test]
    fn text_line_replace_lineno_with_line_number() {
        // user passed -n; rg emitted its (wrong) lineno 3 between path separators.
        // We replace it with our inner-file lineno 1.
        let line = "archive.zip:3:inner.txt:\x1f1:hello world\n";
        let out = process_text_line(line, true);
        assert_eq!(out, "archive.zip:1:inner.txt:hello world\n");
    }

    #[test]
    fn text_line_context_line_hyphen_separator() {
        // context lines (-A/-B/-C) use `-` as separator instead of `:`
        let line = "archive.zip-3-inner.txt:\x1f1:hello world\n";
        let out = process_text_line(line, true);
        assert_eq!(out, "archive.zip-1-inner.txt:hello world\n");
    }

    #[test]
    fn text_line_windows_drive_path() {
        // Windows drive-letter colon must not be mistaken for the lineno separator
        let line = "C:\\archives\\stuff.zip:3:inner.txt:\x1f1:hello\n";
        let out = process_text_line(line, true);
        assert_eq!(out, "C:\\archives\\stuff.zip:1:inner.txt:hello\n");
    }

    #[test]
    fn json_line_strips_marker_fixes_offsets_and_lineno() {
        // Real rg --json --no-line-number output for a line containing our marker.
        // Our lineno is 5, "hello" starts at raw byte 10 in the preprocessed line.
        let rg_json = "{\"type\":\"match\",\"data\":{\"path\":{\"text\":\"a.zip\"},\"lines\":{\"text\":\"prefix:\\u001f5:hello world\"},\"line_number\":null,\"absolute_offset\":0,\"submatches\":[{\"match\":{\"text\":\"hello\"},\"start\":10,\"end\":15}]}}";
        let out = process_json_line(rg_json);
        // marker \u001f5: stripped from text
        assert!(out.contains("\"text\":\"prefix:hello world\""), "text should have marker stripped: {out}");
        // line_number replaced with our lineno 5
        assert!(out.contains("\"line_number\":5"), "line_number should be 5: {out}");
        // submatch offsets adjusted: start 10-3=7, end 15-3=12
        assert!(out.contains("\"start\":7"), "start should be 7: {out}");
        assert!(out.contains("\"end\":12"), "end should be 12: {out}");
    }
}
