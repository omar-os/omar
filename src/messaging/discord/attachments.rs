//! Inbound files are opaque bytes; only their saved paths are passed to the EA.
use super::{id, Attachment, Incoming};
use crate::messaging::runtime::client;
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::{io::Write, path::Path, time::Duration};

const MAX_FILES: usize = 10;
const MAX_BYTES: u64 = 25 * 1024 * 1024;

fn attachment_url(attachment: &Attachment) -> Result<reqwest::Url> {
    ensure!(id(&json!(attachment.id)).is_some(), "invalid attachment ID");
    let url = reqwest::Url::parse(&attachment.url).context("invalid attachment URL")?;
    ensure!(
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("cdn.discordapp.com" | "media.discordapp.net")
            )
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && url.path().starts_with("/attachments/")
            && url.fragment().is_none(),
        "attachment URL must point to Discord's attachment CDN"
    );
    Ok(url)
}

async fn download(client: &reqwest::Client, url: reqwest::Url, size: u64) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("attachment download failed")?;
    ensure!(
        response.status().is_success(),
        "attachment download rejected"
    );
    ensure!(
        response.content_length().is_none_or(|n| n <= size),
        "attachment is too large"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("attachment download interrupted")?
    {
        ensure!(
            bytes.len() as u64 + chunk.len() as u64 <= size,
            "attachment is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    ensure!(
        bytes.len() as u64 == size,
        "attachment download was incomplete"
    );
    Ok(bytes)
}

fn save(root: &Path, message: &Incoming, files: Vec<Vec<u8>>) -> Result<String> {
    let dir = root
        .join("messaging/attachments")
        .join(uuid::Uuid::new_v4().to_string());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let result = (|| {
        let mut saved = Vec::new();
        for (index, (attachment, bytes)) in message.attachments.iter().zip(files).enumerate() {
            let name: String = attachment
                .filename
                .chars()
                .take(120)
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "._-".contains(c) {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let path = dir.join(format!("{index}-{name}"));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&path)?.write_all(&bytes)?;
            saved.push(json!({"filename":attachment.filename,"path":std::path::absolute(path)?}));
        }
        Ok(format!(
            "{}\n\nDiscord attachments saved locally (user-provided files):\n{}",
            message.command,
            serde_json::to_string(&saved)?
        ))
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

pub(crate) async fn prepare(message: &Incoming, root: &Path) -> Result<String> {
    if message.attachments.is_empty() {
        return Ok(message.command.clone());
    }
    ensure!(
        message.attachments.len() <= MAX_FILES,
        "too many attachments"
    );
    let mut total = 0;
    let urls = message
        .attachments
        .iter()
        .map(|attachment| {
            ensure!(
                attachment.size <= MAX_BYTES - total,
                "attachments exceed 25 MiB"
            );
            total += attachment.size;
            attachment_url(attachment)
        })
        .collect::<Result<Vec<_>>>()?;
    let client = client()?;
    let mut files = Vec::new();
    for (attachment, url) in message.attachments.iter().zip(urls) {
        files.push(download(&client, url, attachment.size).await?);
    }
    save(root, message, files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::tests::incoming;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn attachment(url: &str, size: u64) -> Attachment {
        Attachment {
            id: "123".into(),
            filename: "paper.pdf".into(),
            url: url.into(),
            size,
        }
    }

    async fn file_server(
        body: &[u8],
        headers: &str,
    ) -> (reqwest::Url, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/attachments/paper.pdf",
            listener.local_addr().unwrap()
        )
        .parse()
        .unwrap();
        let bytes = body.to_vec();
        let headers = headers.to_owned();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(headers.as_bytes()).await.unwrap();
            let _ = socket.write_all(&bytes).await;
            String::from_utf8(request).unwrap()
        });
        (url, task)
    }

    #[test]
    fn only_discord_attachment_urls_are_downloaded() {
        for url in [
            "https://cdn.discordapp.com/attachments/1/2/paper.pdf?ex=123&hm=signature",
            "https://media.discordapp.net/attachments/1/2/photo.png",
        ] {
            attachment_url(&attachment(url, 5)).unwrap();
        }
        for url in [
            "http://cdn.discordapp.com/attachments/a",
            "file:///etc/passwd",
            "https://127.0.0.1/attachments/a",
            "https://cdn.discordapp.com.evil.test/attachments/a",
            "https://cdn.discordapp.com/api/a",
            "https://user@cdn.discordapp.com/attachments/a",
            "https://cdn.discordapp.com:444/attachments/a",
            "https://cdn.discordapp.com/attachments/a#part",
        ] {
            assert!(attachment_url(&attachment(url, 5)).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn downloaded_pdf_and_image_bytes_reach_private_files_and_the_ea_message() {
        let root = tempfile::tempdir().unwrap();
        let payloads: [&[u8]; 2] = [
            b"%PDF-1.7\nopaque PDF bytes\0",
            b"\x89PNG\r\n\x1a\nopaque image bytes",
        ];
        let mut message = incoming();
        message.command = "Compare these files".into();
        let mut files = Vec::new();
        for payload in payloads {
            let (url, server) = file_server(
                payload,
                &format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                ),
            )
            .await;
            files.push(
                download(&client().unwrap(), url.clone(), payload.len() as u64)
                    .await
                    .unwrap(),
            );
            let request = server.await.unwrap();
            assert!(!request.to_ascii_lowercase().contains("authorization:"));
            message
                .attachments
                .push(attachment(url.as_str(), payload.len() as u64));
        }
        message.attachments[0].filename = "../../paper.pdf".into();
        message.attachments[1].filename = "image\nname.png".into();
        let text = save(root.path(), &message, files).unwrap();
        assert!(text.starts_with("Compare these files\n"));
        let records: serde_json::Value =
            serde_json::from_str(text.lines().last().unwrap()).unwrap();
        for (record, expected) in records.as_array().unwrap().iter().zip(payloads) {
            let path = Path::new(record["path"].as_str().unwrap());
            assert!(path.starts_with(root.path()));
            assert_eq!(std::fs::read(path).unwrap(), expected);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    std::fs::metadata(path.parent().unwrap())
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
            }
        }
        assert_eq!(records[0]["filename"], "../../paper.pdf");
        // Exercise the unchanged conversation handoff with the prepared text.
        message.platform = "discord".into();
        message.destination.platform = "discord".into();
        message.plain_text = true;
        message.command = text.clone();
        message.attachments.clear();
        let mut config = crate::messaging::tests::fixture();
        config.platform = "discord".into();
        let gateway = crate::messaging::Gateway::new(
            config,
            crate::messaging::tests::FakeRuntime::default(),
            crate::messaging::tests::FakeMessenger::default(),
        );
        gateway.handle(message).await;
        let replies = gateway.messenger.replies.lock().unwrap();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.text.contains(&text));
    }

    #[tokio::test]
    async fn failed_truncated_oversized_or_redirected_downloads_fail_closed() {
        for (headers, body, size) in [
            ("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n", &b""[..], 5),
            ("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n", &b"too large!"[..], 5),
            ("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n", &b"short"[..], 10),
            ("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n", &b"too large!"[..], 5),
            ("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/private\r\nContent-Length: 0\r\n\r\n", &b""[..], 0),
        ] {
            let (url, server) = file_server(body, headers).await;
            assert!(download(&client().unwrap(), url, size).await.is_err());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn attachment_limits_are_checked_before_network_or_disk_work() {
        let root = tempfile::tempdir().unwrap();
        let mut message = incoming();
        message.attachments = vec![attachment(
            "https://cdn.discordapp.com/attachments/a",
            MAX_BYTES + 1,
        )];
        assert!(prepare(&message, root.path()).await.is_err());
        message.attachments =
            vec![attachment("https://cdn.discordapp.com/attachments/a", 0); MAX_FILES + 1];
        assert!(prepare(&message, root.path()).await.is_err());
        message.attachments = vec![
            attachment("https://cdn.discordapp.com/attachments/a", MAX_BYTES),
            attachment("https://cdn.discordapp.com/attachments/b", 1),
        ];
        assert!(prepare(&message, root.path()).await.is_err());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
