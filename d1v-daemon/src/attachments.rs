//! Attachments and mentions of `sessions.send`.
//!
//! The app and the daemon run on the same Mac, so only paths cross the socket. Pictures
//! and PDFs are copied into `<home>/attachments/<session_id>/<sha256 prefix>.<ext>` at
//! send time, so history replay does not depend on a temporary file the app may delete;
//! the model gets them as native parts of the user message. Other files are neither
//! copied nor inlined: the model gets their path and size and reads them itself.
//! Mentions are resolved once, at send time, so the text the model reads for them never
//! changes afterwards (which keeps the provider's prompt cache valid).

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use d1v_core::{CoreError, Result, SessionStore};
use d1v_proto::{Attachment, AttachmentKind, Mention};
use sha2::{Digest, Sha256};

/// Attachments one message may carry.
pub const MAX_ATTACHMENTS: usize = 10;
/// Largest picture or PDF, in bytes.
pub const MAX_MEDIA_BYTES: u64 = 10 * 1024 * 1024;
/// Hex digits of the content hash in a stored file's name.
const HASH_PREFIX: usize = 16;

/// The types the model may receive natively.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
const PDF_TYPE: &str = "application/pdf";

/// What the bytes are, from their first bytes.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"%PDF-") {
        Some(PDF_TYPE)
    } else {
        None
    }
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "pdf",
    }
}

fn invalid(attachment: &Attachment, why: impl std::fmt::Display) -> CoreError {
    let name = if attachment.name.is_empty() {
        &attachment.path
    } else {
        &attachment.name
    };
    CoreError::Invalid(format!("attachment {name}: {why}"))
}

/// Checks every attachment and copies pictures and PDFs under `root`. Fails the whole
/// message on the first problem, naming the file. Returns the attachments as the
/// `message` event carries them: stored path (or the original one for `file`), name,
/// type and size.
pub fn prepare(
    root: &Path,
    session_id: &str,
    attachments: &[Attachment],
) -> Result<Vec<Attachment>> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(CoreError::Invalid(format!(
            "at most {MAX_ATTACHMENTS} attachments per message, got {}",
            attachments.len()
        )));
    }
    let dir = root.join("attachments").join(session_id);
    attachments
        .iter()
        .map(|attachment| prepare_one(&dir, attachment))
        .collect()
}

fn prepare_one(dir: &Path, attachment: &Attachment) -> Result<Attachment> {
    let path = Path::new(&attachment.path);
    if !path.is_absolute() {
        return Err(invalid(attachment, "the path must be absolute"));
    }
    // Windows: opening `\\host\share\x` signs in to `host` with the user's
    // credentials, so shares and device paths are refused without being opened.
    #[cfg(windows)]
    if !d1v_tools::permissions::is_local_path(path) {
        return Err(invalid(
            attachment,
            "it is a network or device path; attach a local copy instead",
        ));
    }
    let metadata = std::fs::metadata(path)
        .map_err(|error| invalid(attachment, format_args!("cannot be read: {error}")))?;
    let name = if attachment.name.trim().is_empty() {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| attachment.path.clone())
    } else {
        attachment.name.trim().to_string()
    };
    if attachment.kind == AttachmentKind::File {
        return Ok(Attachment {
            path: attachment.path.clone(),
            name,
            mime: attachment.mime.clone(),
            kind: AttachmentKind::File,
            size: metadata.is_file().then_some(metadata.len()),
        });
    }

    let allowed: &[&str] = match attachment.kind {
        AttachmentKind::Image => &IMAGE_TYPES,
        _ => &[PDF_TYPE],
    };
    if let Some(mime) = &attachment.mime
        && !allowed.contains(&mime.as_str())
    {
        return Err(invalid(
            attachment,
            format_args!(
                "type {mime} is not supported for {}; use {}",
                kind_word(attachment.kind),
                allowed.join(", ")
            ),
        ));
    }
    if !metadata.is_file() {
        return Err(invalid(attachment, "is not a file"));
    }
    if metadata.len() > MAX_MEDIA_BYTES {
        return Err(invalid(
            attachment,
            format_args!(
                "is {} bytes; pictures and PDFs may be at most {MAX_MEDIA_BYTES} bytes (10 MB)",
                metadata.len()
            ),
        ));
    }
    // Read at most one byte past the limit: the file may have grown since `metadata`.
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_MEDIA_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| invalid(attachment, format_args!("cannot be read: {error}")))?;
    if bytes.len() as u64 > MAX_MEDIA_BYTES {
        return Err(invalid(
            attachment,
            "is larger than 10 MB; pictures and PDFs may be at most 10 MB",
        ));
    }
    let Some(mime) = sniff(&bytes).filter(|mime| allowed.contains(mime)) else {
        return Err(invalid(
            attachment,
            format_args!(
                "is not a {}; supported: {}",
                kind_word(attachment.kind),
                allowed.join(", ")
            ),
        ));
    };
    let hash = Sha256::digest(&bytes);
    let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    let stored = dir.join(format!("{}.{}", &hex[..HASH_PREFIX], extension(mime)));
    if !stored.is_file() {
        std::fs::create_dir_all(dir)
            .map_err(|error| CoreError::Other(format!("cannot store attachments: {error}")))?;
        // Write beside it and rename, so a reader never sees half a file.
        let partial = stored.with_extension("partial");
        std::fs::write(&partial, &bytes)
            .and_then(|()| std::fs::rename(&partial, &stored))
            .map_err(|error| CoreError::Other(format!("cannot store {name}: {error}")))?;
    }
    Ok(Attachment {
        path: stored.to_string_lossy().into_owned(),
        name,
        mime: Some(mime.to_string()),
        kind: attachment.kind,
        size: Some(bytes.len() as u64),
    })
}

fn kind_word(kind: AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Image => "picture",
        AttachmentKind::Pdf => "PDF",
        AttachmentKind::File => "file",
    }
}

/// Fills in what the daemon knows about each mention: a file's absolute path and
/// whether it exists, a session's current title and state.
pub fn resolve_mentions(
    cwd: &Path,
    mentions: &[Mention],
    sessions: &dyn SessionStore,
) -> Vec<Mention> {
    mentions
        .iter()
        .map(|mention| match mention {
            Mention::File { path, .. } => {
                let given = PathBuf::from(path);
                let absolute = if given.is_absolute() {
                    given
                } else {
                    cwd.join(given)
                };
                // Windows: `src/x.rs` joined onto `C:\proj` reads `C:\proj\src/x.rs`.
                #[cfg(windows)]
                let absolute = PathBuf::from(absolute.to_string_lossy().replace('/', "\\"));
                // Windows: a share is not opened just to see whether it exists.
                #[cfg(windows)]
                if !d1v_tools::permissions::is_local_path(&absolute) {
                    return Mention::File {
                        path: path.clone(),
                        exists: None,
                        resolved_path: Some(absolute.to_string_lossy().into_owned()),
                    };
                }
                Mention::File {
                    path: path.clone(),
                    exists: Some(absolute.exists()),
                    resolved_path: Some(absolute.to_string_lossy().into_owned()),
                }
            }
            Mention::Session {
                session_id, title, ..
            } => match sessions.session(session_id) {
                Ok(session) => Mention::Session {
                    session_id: session_id.clone(),
                    title: Some(session.title),
                    state: Some(session.state),
                },
                Err(_) => Mention::Session {
                    session_id: session_id.clone(),
                    title: title.clone(),
                    state: None,
                },
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn attachment(path: &Path, kind: AttachmentKind, mime: Option<&str>) -> Attachment {
        Attachment {
            path: path.to_string_lossy().into_owned(),
            name: String::new(),
            mime: mime.map(str::to_string),
            kind,
            size: None,
        }
    }

    #[test]
    fn pictures_and_pdfs_are_copied_by_content_hash() {
        let home = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let png = files.path().join("shot.png");
        std::fs::write(&png, PNG).unwrap();
        let pdf = files.path().join("spec.pdf");
        std::fs::write(&pdf, b"%PDF-1.7\n...").unwrap();
        let csv = files.path().join("data.csv");
        std::fs::write(&csv, b"a,b\n1,2\n").unwrap();
        let prepared = prepare(
            home.path(),
            "ses_1",
            &[
                attachment(&png, AttachmentKind::Image, Some("image/png")),
                attachment(&pdf, AttachmentKind::Pdf, None),
                attachment(&csv, AttachmentKind::File, None),
            ],
        )
        .unwrap();
        let dir = home.path().join("attachments/ses_1");
        assert!(Path::new(&prepared[0].path).starts_with(&dir));
        assert!(prepared[0].path.ends_with(".png"));
        assert_eq!(prepared[0].name, "shot.png");
        assert_eq!(prepared[0].mime.as_deref(), Some("image/png"));
        assert_eq!(prepared[0].size, Some(PNG.len() as u64));
        assert_eq!(std::fs::read(&prepared[0].path).unwrap(), PNG);
        assert!(prepared[1].path.ends_with(".pdf"));
        assert_eq!(prepared[1].mime.as_deref(), Some(PDF_TYPE));
        // A plain file stays where it is.
        assert_eq!(prepared[2].path, csv.to_string_lossy());
        assert_eq!(prepared[2].size, Some(8));
        // The copy survives the original.
        std::fs::remove_file(&png).unwrap();
        assert!(Path::new(&prepared[0].path).is_file());
        // The same bytes again are stored once.
        std::fs::write(&png, PNG).unwrap();
        let again = prepare(
            home.path(),
            "ses_1",
            &[attachment(&png, AttachmentKind::Image, None)],
        )
        .unwrap();
        assert_eq!(again[0].path, prepared[0].path);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn bad_attachments_fail_the_send_naming_the_file() {
        let home = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let text = files.path().join("notes.png");
        std::fs::write(&text, b"not a picture").unwrap();
        let big = files.path().join("big.png");
        let mut bytes = PNG.to_vec();
        bytes.resize(MAX_MEDIA_BYTES as usize + 1, 0);
        std::fs::write(&big, &bytes).unwrap();
        let png = files.path().join("ok.png");
        std::fs::write(&png, PNG).unwrap();

        let error = |list: &[Attachment]| prepare(home.path(), "s", list).unwrap_err().to_string();
        let message = error(&[attachment(&text, AttachmentKind::Image, None)]);
        assert!(
            message.contains("notes.png") && message.contains("not a picture"),
            "{message}"
        );
        let message = error(&[attachment(&big, AttachmentKind::Image, None)]);
        assert!(
            message.contains("big.png") && message.contains("10 MB"),
            "{message}"
        );
        let message = error(&[attachment(&png, AttachmentKind::Image, Some("image/tiff"))]);
        assert!(message.contains("image/tiff"), "{message}");
        let message = error(&[attachment(&png, AttachmentKind::Pdf, None)]);
        assert!(message.contains("not a PDF"), "{message}");
        let message = error(&[attachment(
            Path::new("rel.png"),
            AttachmentKind::Image,
            None,
        )]);
        assert!(message.contains("absolute"), "{message}");
        let message = error(&[attachment(
            &files.path().join("gone.png"),
            AttachmentKind::File,
            None,
        )]);
        assert!(message.contains("gone.png"), "{message}");
        let many = vec![attachment(&png, AttachmentKind::Image, None); MAX_ATTACHMENTS + 1];
        assert!(error(&many).contains("at most 10"));
        assert!(matches!(
            prepare(
                home.path(),
                "s",
                &[attachment(&big, AttachmentKind::Image, None)]
            ),
            Err(CoreError::Invalid(_))
        ));
        // Nothing was stored for the failed sends.
        assert!(!home.path().join("attachments/s").exists());
    }
}
