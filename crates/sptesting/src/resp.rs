//! Minimal Redis client (RESP2 over TCP): sptesting only runs commands whose reply it does not
//! read, to fill and empty the databases of the tests.

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::error::{Result, ScenarioError};

pub(crate) struct RedisConnection {
    stream: BufReader<TcpStream>,
}

impl RedisConnection {
    pub async fn connect(port: u16) -> Result<Self> {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|error| redis_error(b"CONNECT", error))?;
        Ok(Self {
            stream: BufReader::new(stream),
        })
    }

    /// Sends a command and waits for its reply; an error reply is an error.
    pub async fn run(&mut self, arguments: &[&[u8]]) -> Result<()> {
        let name = arguments.first().copied().unwrap_or_default();
        let mut request = format!("*{}\r\n", arguments.len()).into_bytes();
        for argument in arguments {
            request.extend_from_slice(format!("${}\r\n", argument.len()).as_bytes());
            request.extend_from_slice(argument);
            request.extend_from_slice(b"\r\n");
        }
        self.stream
            .get_mut()
            .write_all(&request)
            .await
            .map_err(|error| redis_error(name, error))?;
        self.skip_reply(name).await
    }

    /// Reads one reply (with all the elements of an array).
    async fn skip_reply(&mut self, name: &[u8]) -> Result<()> {
        let mut pending: i64 = 1;
        while pending > 0 {
            pending -= 1;
            let mut line = Vec::new();
            self.stream
                .read_until(b'\n', &mut line)
                .await
                .map_err(|error| redis_error(name, error))?;
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end();
            let (kind, rest) = text.split_at(text.len().min(1));
            let length = || {
                rest.parse::<i64>()
                    .map_err(|_| redis_error(name, format!("unexpected reply `{text}`")))
            };
            match kind {
                "+" | ":" => {}
                "-" => return Err(redis_error(name, rest)),
                "$" => {
                    let length = length()?;
                    if length >= 0 {
                        let mut skipped = vec![0; usize::try_from(length).unwrap_or(0) + 2];
                        self.stream
                            .read_exact(&mut skipped)
                            .await
                            .map_err(|error| redis_error(name, error))?;
                    }
                }
                "*" => pending += length()?.max(0),
                _ => return Err(redis_error(name, format!("unexpected reply `{text}`"))),
            }
        }
        Ok(())
    }
}

fn redis_error(command: &[u8], message: impl std::fmt::Display) -> ScenarioError {
    ScenarioError::Redis {
        command: String::from_utf8_lossy(command).into_owned(),
        message: message.to_string(),
    }
}
