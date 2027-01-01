//! A stand-in for a service's API, for testing integrations without an account.

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Answer one request with each of `answers` (a status and a body), in order.
///
/// Returns the URL to send them to, and a task that ends with the requests as
/// they were received, once all of them were.
pub async fn serve(answers: Vec<(u16, String)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("can listen");
    let url = format!("http://{}", listener.local_addr().expect("has an address"));

    let requests = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, answer) in answers {
            let (stream, _) = listener.accept().await.expect("can accept");
            let mut stream = BufReader::new(stream);

            let mut request = String::new();
            let mut length = 0;
            while !request.ends_with("\r\n\r\n") {
                let mut line = String::new();
                stream.read_line(&mut line).await.expect("can read");
                let header = line.to_ascii_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().expect("a length");
                }
                request.push_str(&line);
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.expect("can read");
            request.push_str(&String::from_utf8(body).expect("a text body"));
            requests.push(request);

            let response = format!(
                "HTTP/1.1 {status} Status\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("can write");
        }
        requests
    });
    (url, requests)
}
