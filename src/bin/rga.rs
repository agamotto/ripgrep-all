use anyhow::Result;
use rga::adapters::custom::map_exe_error;
use rga::adapters::*;
use rga::config::{RgaConfig, split_args};
use rga::matching::*;
use rga::print_dur;
use ripgrep_all as rga;
use structopt::StructOpt;

use schemars::schema_for;
use std::io::{BufReader, BufWriter, Read, Write};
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

    let needs_postprocessing = any_path_requires_preproc(&passthrough_args, &adapters);

    let mut cmd = Command::new("rg");
    cmd.arg("--smart-case")
        .arg("--no-line-number")
        .arg("--pre")
        .arg(preproc_exe)
        .arg("--pre-glob")
        .arg(pre_glob)
        .args(&passthrough_args);

    if needs_postprocessing {
        cmd.stdout(Stdio::piped());
    }
    cmd.stderr(Stdio::inherit());

    log::debug!("rg command to run: {:?}", cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| map_exe_error(e, "rg", "Please make sure you have ripgrep installed."))?;

    if needs_postprocessing {
        let rg_stdout = child.stdout.take().expect("rg stdout should be captured");
        let mut reader = BufReader::new(rg_stdout);
        let mut output = Vec::new();
        reader.read_to_end(&mut output)?;

        let stdout = std::io::stdout();
        let mut writer = BufWriter::new(stdout.lock());

        if output.contains(&0x1f) || (is_json && output.windows(6).any(|w| w == b"\\u001f")) {
            let text = String::from_utf8_lossy(&output);
            for line in text.lines() {
                let mut line_with_newline = line.to_string();
                line_with_newline.push('\n');
                if line.contains('\x1f') || line.contains("\\u001f") {
                    let processed = if is_json {
                        process_json_line(&line_with_newline)
                    } else {
                        process_text_line(&line_with_newline, has_line_number)
                    };
                    writer.write_all(processed.as_bytes())?;
                } else {
                    writer.write_all(line_with_newline.as_bytes())?;
                }
            }
        } else {
            writer.write_all(&output)?;
        }
        writer.flush()?;
    }

    let result = child.wait()?;

    log::debug!("running rg took {}", print_dur(before));
    if !result.success() {
        std::process::exit(result.code().unwrap_or(1));
    }
    Ok(())
}

fn any_path_requires_preproc(
    passthrough_args: &[std::ffi::OsString],
    adapters: &[std::sync::Arc<dyn FileAdapter>],
) -> bool {
    let extensions: Vec<String> = adapters
        .iter()
        .flat_map(|a| &a.metadata().fast_matchers)
        .flat_map(|m| match m {
            FastFileMatcher::FileExtension(ext) => vec![ext.clone(), ext.to_ascii_uppercase()],
        })
        .collect();

    let archive_exts = ["zip", "ZIP", "jar", "JAR", "tar", "TAR", "gz", "GZ", "bz2", "BZ2", "xz", "XZ", "zst", "ZST", "tgz", "TGZ", "tbz", "TBZ", "tbz2", "TBZ2", "als", "ALS"];

    let has_archive_ext = |path: &std::path::Path| -> bool {
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if archive_exts.contains(&ext) {
                return true;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let combined = format!("{}.{}", stem, ext);
                for e in &extensions {
                    if combined.ends_with(e) {
                        return true;
                    }
                }
            }
        }
        false
    };

    for arg in passthrough_args {
        if let Some(s) = arg.to_str() {
            let path = std::path::Path::new(s);
            if has_archive_ext(path) {
                return true;
            }
            if path.is_dir() {
                return true;
            }
        }
    }

    false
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

    if has_line_number {
        let first_colon = match before_marker.find(':') {
            Some(c) => c,
            None => return format!("{}{}:{}", before_marker, our_lineno, &after_marker[colon_pos + 1..]),
        };
        let second_colon = match before_marker[first_colon + 1..].find(':') {
            Some(c) => first_colon + 1 + c,
            None => return format!("{}:{}:{}", &before_marker[..first_colon + 1], our_lineno, &after_marker[colon_pos + 1..]),
        };
        let global_lineno = &before_marker[first_colon + 1..second_colon];
        if global_lineno.chars().all(|c| c.is_ascii_digit()) && !global_lineno.is_empty() {
            return format!(
                "{}{}{}{}",
                &before_marker[..first_colon + 1],
                our_lineno,
                &before_marker[second_colon..],
                &after_marker[colon_pos + 1..]
            );
        }
        format!("{}{}:{}", before_marker, our_lineno, &after_marker[colon_pos + 1..])
    } else {
        format!("{}{}:{}", before_marker, our_lineno, &after_marker[colon_pos + 1..])
    }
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