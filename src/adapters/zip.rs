use super::*;
use crate::print_bytes;
use anyhow::*;
use async_stream::stream;
use lazy_static::lazy_static;
use log::*;
use std::path::PathBuf;
use std::result::Result::{Err, Ok};

// TODO: allow users to configure file extensions instead of hard coding the list
// https://github.com/phiresky/ripgrep-all/pull/208#issuecomment-2173241243
static EXTENSIONS: &[&str] = &["zip", "jar", "xpi", "kra", "snagx"];

lazy_static! {
    static ref METADATA: AdapterMeta = AdapterMeta {
        name: "zip".to_owned(),
        version: 1,
        description: "Reads a zip file as a stream and recurses down into its contents".to_owned(),
        recurses: true,
        fast_matchers: EXTENSIONS
            .iter()
            .map(|s| FastFileMatcher::FileExtension(s.to_string()))
            .collect(),
        slow_matchers: Some(vec![FileMatcher::MimeType("application/zip".to_owned())]),
        keep_fast_matchers_if_accurate: false,
        disabled_by_default: false,
    };
}
#[derive(Default, Clone)]
pub struct ZipAdapter;

impl ZipAdapter {
    pub fn new() -> Self {
        Self
    }
}
impl GetMetadata for ZipAdapter {
    fn metadata(&self) -> &AdapterMeta {
        &METADATA
    }
}

#[async_trait]
impl FileAdapter for ZipAdapter {
    async fn adapt(
        &self,
        ai: AdaptInfo,
        _detection_reason: &FileMatcher,
    ) -> Result<AdaptedFilesIterBox> {
        let AdaptInfo {
            inp,
            filepath_hint,
            archive_recursion_depth,
            postprocess,
            line_prefix,
            config,
            is_real_file,
            ..
        } = ai;
        if is_real_file {
            use async_zip::tokio::read::fs::ZipFileReader;
            use tokio_util::compat::FuturesAsyncReadCompatExt;

            let zip = ZipFileReader::new(&filepath_hint).await?;
            let entries = zip.file().entries().to_vec();

            let s = stream! {
                for (i, file) in entries.iter().enumerate() {
                    let filename = match file.filename().as_str() {
                        Ok(s) => s.to_owned(),
                        Err(_) => {
                            warn!("Non-UTF-8 filename in zip, skipping entry");
                            continue;
                        }
                    };
                    if matches!(file.dir(), Ok(true)) {
                        continue;
                    }

                    let reader = match zip.reader_without_entry(i).await {
                        Ok(r) => r,
                        Err(e) => {
                            warn!("Failed to open entry {filename} in zip: {e}, skipping");
                            continue;
                        }
                    };

                    debug!(
                        "{}{}|{}: {} ({} packed)",
                        line_prefix,
                        filepath_hint.display(),
                        filename,
                        print_bytes(file.uncompressed_size() as f64),
                        print_bytes(file.compressed_size() as f64)
                    );
                    let new_line_prefix = format!("{}{}: ", line_prefix, filename);
                    let fname = PathBuf::from(&filename);

                    yield Ok(AdaptInfo {
                        filepath_hint: fname,
                        is_real_file: false,
                        inp: Box::pin(reader.compat()),
                        line_prefix: new_line_prefix,
                        archive_recursion_depth: archive_recursion_depth + 1,
                        postprocess,
                        config: config.clone(),
                    });
                }
            };

            Ok(Box::pin(s))
        } else {
            use async_zip::base::read::stream::ZipFileReader;
            use tokio_util::compat::TokioAsyncReadCompatExt;

            let compat = tokio::io::BufReader::new(inp).compat();
            let mut reader = ZipFileReader::new(compat);

            let s = stream! {
                loop {
                    let mut reading = match reader.next_with_entry().await {
                        Ok(Some(r)) => r,
                        Ok(None) => break,
                        Err(e) => {
                            warn!("Error reading zip entry: {:#}", e);
                            break;
                        }
                    };

                    let entry = reading.reader().entry();
                    let filename = match entry.filename().as_str() {
                        Ok(s) => s.to_owned(),
                        Err(_) => {
                            warn!("Non-UTF-8 filename in zip, skipping entry");
                            reader = match reading.skip().await {
                                Ok(r) => r,
                                Err(e) => {
                                    warn!("Failed to skip entry in zip: {e}");
                                    break;
                                }
                            };
                            continue;
                        }
                    };
                    if matches!(entry.dir(), Ok(true)) {
                        reader = match reading.skip().await {
                            Ok(r) => r,
                            Err(e) => {
                                warn!("Failed to skip directory entry in zip: {e}");
                                break;
                            }
                        };
                        continue;
                    }

                    debug!(
                        "{}{}|{}: {} ({} packed)",
                        line_prefix,
                        filepath_hint.display(),
                        filename,
                        print_bytes(entry.uncompressed_size() as f64),
                        print_bytes(entry.compressed_size() as f64)
                    );
                    let new_line_prefix = format!("{}{}: ", line_prefix, filename);
                    let fname = PathBuf::from(&filename);

                    let mut buf = Vec::new();
                    if let Err(e) = reading.reader_mut().read_to_end_checked(&mut buf).await {
                        warn!("Failed to read entry {filename} from zip: {e}, skipping");
                        reader = match reading.skip().await {
                            Ok(r) => r,
                            Err(e2) => {
                                warn!("Failed to skip entry in zip: {e2}");
                                break;
                            }
                        };
                        continue;
                    }

                    reader = match reading.done().await {
                        Ok(r) => r,
                        Err(e) => {
                            warn!("Failed to finalize entry {filename} in zip: {e}");
                            break;
                        }
                    };

                    yield Ok(AdaptInfo {
                        filepath_hint: fname,
                        is_real_file: false,
                        inp: Box::pin(std::io::Cursor::new(buf)),
                        line_prefix: new_line_prefix,
                        archive_recursion_depth: archive_recursion_depth + 1,
                        postprocess,
                        config: config.clone(),
                    });
                }
            };

            Ok(Box::pin(s))
        }
    }
}

#[cfg(test)]
mod test {
    use async_zip::tokio::write::ZipFileWriter;
    use async_zip::{Compression, ZipEntryBuilder};

    use super::*;
    use crate::{preproc::loop_adapt, test_utils::*};
    use pretty_assertions::assert_eq;

    #[async_recursion::async_recursion]
    async fn create_zip(fname: &str, content: &str, add_inner: bool) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut zip = ZipFileWriter::with_tokio(&mut buf);

        let options = ZipEntryBuilder::new(fname.to_string().into(), Compression::Stored);
        zip.write_entry_whole(options, content.as_bytes()).await?;

        if add_inner {
            let opts = ZipEntryBuilder::new("inner.zip".to_string().into(), Compression::Stored);
            zip.write_entry_whole(
                opts,
                &create_zip("inner.txt", "inner text file", false).await?,
            )
            .await?;
        }
        zip.close().await?;
        Ok(buf)
    }

    #[tokio::test]
    async fn only_seek_zip_fs() -> Result<()> {
        let zip = test_data_dir().join("only-seek-zip.zip");
        let (a, d) = simple_fs_adapt_info(&zip).await?;
        let _v = adapted_to_vec(loop_adapt(&ZipAdapter::new(), d, a).await?).await?;

        Ok(())
    }
    #[tokio::test]
    async fn recurse() -> Result<()> {
        let zipfile = create_zip("outer.txt", "outer text file", true).await?;
        let adapter = ZipAdapter::new();

        let (a, d) = simple_adapt_info(
            &PathBuf::from("outer.zip"),
            Box::pin(std::io::Cursor::new(zipfile)),
        );
        let buf = adapted_to_vec(loop_adapt(&adapter, d, a).await?).await?;

        assert_eq!(
            String::from_utf8(buf)?,
            "PREFIX:outer.txt: \x1f1:outer text file\nPREFIX:inner.zip: inner.txt: \x1f1:inner text file\n",
        );

        Ok(())
    }
}