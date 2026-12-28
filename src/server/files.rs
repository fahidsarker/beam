//! Requests about mounts.

use std::io::Write;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::{Goal, MAX_FILE_REQUEST, Server, Verified, check_id, failed};
use crate::db::Peer;
use crate::protocol::*;
use crate::util::now_ms;

pub async fn handle(State(server): State<Arc<Server>>, request: Request) -> Response {
    let node = &server.node;
    let mut request = match Verified::check(node, request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    if !request.is_private() {
        return request.reply_to::<()>(node, Err(Refusal::EncryptionRequired));
    }
    let asked = match request.message(MAX_FILE_REQUEST).await {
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
        let done = |what| {
            tracing::info!("{} {what}", peer.name);
            request.reply_to(node, Ok(Answer::Ok(())))
        };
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
            FileRequest::Upload(offer) => match self.consider_upload(peer, offer) {
                Ok(accepted) => {
                    tracing::info!("{} is uploading something", peer.name);
                    return request.reply_to(node, Ok(Answer::Ok(accepted)));
                }
                Err(Refusal::Files(problem)) => problem,
                Err(refusal) => return request.reply_to::<()>(node, Err(refusal)),
            },
            FileRequest::Count { path } => match serving.count(peer, &path) {
                Ok(counted) => return request.reply_to(node, Ok(Answer::Ok(counted))),
                Err(problem) => problem,
            },
            FileRequest::Start { path } => match serving.start(peer, &path) {
                Ok(text) => {
                    tracing::debug!("{} looked into a file", peer.name);
                    let is_text = text.is_some();
                    let text = text.unwrap_or_default();
                    let write = move |out: &mut dyn Write| Ok(out.write_all(text.as_bytes())?);
                    return request.reply_with(node, Answer::Ok(is_text), write);
                }
                Err(problem) => problem,
            },
            FileRequest::Move { from, to } => match serving.move_to(peer, &from, &to) {
                Ok(()) => return done("moved something"),
                Err(problem) => problem,
            },
            FileRequest::CreateFolder { path } => match serving.create_folder(peer, &path) {
                Ok(()) => return done("created a folder"),
                Err(problem) => problem,
            },
            FileRequest::Delete { path } => match serving.delete(peer, &path) {
                Ok(()) => return done("deleted something"),
                Err(problem) => problem,
            },
        };
        let reason = problem.for_log();
        tracing::warn!("refused a file request from {}: {reason}", peer.name);
        request.reply_to(node, Ok(Answer::<()>::Err(problem)))
    }

    /// Accepts the content of an upload, if it can be saved.
    fn consider_upload(&self, peer: &Peer, asked: UploadOffer) -> Result<UploadAccepted, Refusal> {
        check_id(&asked.id)?;
        let offer = Offer {
            id: asked.id.clone(),
            copied_at: now_ms(),
            parts: vec![asked.part.clone()],
            manual: true,
        };
        if files(&offer.parts).is_none_or(|part| part.entries == 0) {
            return Err(Refusal::Invalid("there are no files in it".into()));
        }
        let considered = self.serving.consider(peer, asked);
        let (upload, target) = considered.map_err(Refusal::Files)?;
        let is_low = self.health.is_low_on_space(&target.existing, offer.size());
        if is_low.map_err(failed)? {
            return Err(Refusal::Files(FileProblem::LowSpace));
        }
        self.accept(peer, offer, Goal::Mount(Arc::new(upload)))?;
        Ok(UploadAccepted {
            folder: target.folder.to_string_lossy().into_owned(),
        })
    }
}
