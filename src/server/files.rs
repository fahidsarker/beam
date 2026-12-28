//! Requests about mounts.

use std::io::Write;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::{Server, Verified, failed};
use crate::crypto::stream::Mode;
use crate::protocol::*;

pub async fn handle(State(server): State<Arc<Server>>, request: Request) -> Response {
    let node = &server.node;
    let mut request = match Verified::check(node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    // Whatever the settings say: names and content never travel in a way that others can read.
    if [request.mode, request.reply_mode] != [Mode::Encrypted; 2] {
        return request.reply_to::<()>(node, Err(Refusal::EncryptionRequired));
    }
    let asked = match request.message().await {
        Ok(asked) => asked,
        Err(refusal) => return request.reply_to::<()>(node, Err(refusal)),
    };
    let (answering, asking) = (server.clone(), request);
    let answer = move || answering.answer(&asking, asked);
    let answer = tokio::task::spawn_blocking(answer).await;
    answer.unwrap_or_else(|error| {
        failed(error.into());
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

impl Server {
    /// May block. The content of the reply is read after this, while it is sent.
    fn answer(&self, request: &Verified, asked: FileRequest) -> Response {
        let (node, serving, peer) = (&self.node, &self.serving, &request.peer);
        type Answer<T> = Result<T, FileProblem>;
        let problem = match asked {
            FileRequest::List { path } => match serving.list(peer, &path) {
                Ok((listing, entries)) => {
                    tracing::debug!("{} looked into a folder", peer.name);
                    let write = move |out: &mut dyn Write| Ok(out.write_all(&entries)?);
                    return request.reply_with(node, Answer::Ok(listing), write);
                }
                Err(problem) => problem,
            },
            FileRequest::Open { path } => match serving.open(peer, &path) {
                Ok(opened) => {
                    tracing::info!("{} is downloading something", peer.name);
                    return request.reply_to(node, Ok(Answer::Ok(opened)));
                }
                Err(problem) => problem,
            },
            FileRequest::Read { id, position } => match serving.read(peer, &id, position) {
                Ok(piece) => {
                    return request.reply_with(node, Answer::Ok(()), |out| piece.write(out));
                }
                Err(problem) => problem,
            },
        };
        let reason = problem.for_log();
        tracing::warn!("refused a file request from {}: {reason}", peer.name);
        request.reply_to(node, Ok(Answer::<()>::Err(problem)))
    }
}
