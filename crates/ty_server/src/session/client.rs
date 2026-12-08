use crate::Session;
use crate::server::{Action, ConnectionSender, SendRequest};
use crate::server::{Event, MainLoopSender};
use lsp_server::{ErrorCode, Message, Notification, RequestId, ResponseError};
use serde_json::Value;
use std::fmt::Display;

#[derive(Debug, Clone)]
pub(crate) struct Client {
    main_loop_sender: MainLoopSender,
    client_sender: ConnectionSender,
}

impl Client {
    pub(crate) fn new(main_loop_sender: MainLoopSender, client_sender: ConnectionSender) -> Self {
        Self {
            main_loop_sender,
            client_sender,
        }
    }

    pub(crate) fn send_request<R>(
        &self,
        session: &Session,
        params: R::Params,
        response_handler: impl FnOnce(&Client, R::Result) + Send + 'static,
    ) where
        R: lsp_types::Request,
    {
        self.send_request_raw(
            session,
            SendRequest {
                method: R::METHOD.to_string(),
                params: serde_json::to_value(params).expect("Params to be serializable"),
                response_handler: ClientResponseHandler::for_request::<R>(response_handler),
            },
        );
    }

    pub(crate) fn send_deferred_request<R>(
        &self,
        params: R::Params,
        response_handler: impl FnOnce(&Client, R::Result) + Send + 'static,
    ) where
        R: lsp_types::Request,
    {
        self.main_loop_sender
            .send(Event::Action(Action::SendRequest(SendRequest {
                method: R::METHOD.to_string(),
                params: serde_json::to_value(params).expect("Params to be serializable"),
                response_handler: ClientResponseHandler::for_request::<R>(response_handler),
            })))
            .unwrap();
    }

    pub(crate) fn send_request_raw(&self, session: &Session, request: SendRequest) {
        let id = session
            .request_queue()
            .outgoing()
            .register(request.response_handler);

        if let Err(err) = self
            .client_sender
            .send(Message::Request(lsp_server::Request {
                id,
                method: request.method.clone(),
                params: request.params,
            }))
        {
            tracing::error!(
                "Failed to send request `{}` because the client sender is closed: {err}",
                request.method
            );
        }
    }

    pub(crate) fn send_notification<N>(&self, params: N::Params)
    where
        N: lsp_types::Notification,
    {
        if let Err(err) =
            self.client_sender
                .send(lsp_server::Message::Notification(Notification::new(
                    N::METHOD.to_string(),
                    params,
                )))
        {
            tracing::error!(
                "Failed to send notification `{method}` because the client sender is closed: {err}",
                method = N::METHOD,
            );
        }
    }

    pub(crate) fn try_send_notification<N>(&self, params: N::Params)
    where
        N: lsp_types::Notification,
    {
        let _ = self
            .client_sender
            .try_send(lsp_server::Message::Notification(Notification::new(
                N::METHOD.to_string(),
                params,
            )));
    }

    #[expect(dead_code)]
    fn send_notification_no_params(&self, method: &str) {
        if let Err(err) =
            self.client_sender
                .send(lsp_server::Message::Notification(Notification::new(
                    method.to_string(),
                    Value::Null,
                )))
        {
            tracing::error!(
                "Failed to send notification `{method}` because the client sender is closed: {err}",
            );
        }
    }

    pub(crate) fn respond<R>(&self, id: &RequestId, result: crate::server::Result<R>)
    where
        R: serde::Serialize,
    {
        let response = match result {
            Ok(res) => lsp_server::Response::new_ok(id.clone(), res),
            Err(crate::server::Error { code, error }) => {
                lsp_server::Response::new_err(id.clone(), code as i32, error.to_string())
            }
        };

        self.main_loop_sender
            .send(Event::Action(Action::SendResponse(response)))
            .unwrap();
    }

    pub(crate) fn respond_err(&self, id: RequestId, error: lsp_server::ResponseError) {
        let response = lsp_server::Response {
            id,
            response_result: Err(error),
        };

        self.main_loop_sender
            .send(Event::Action(Action::SendResponse(response)))
            .unwrap();
    }

    pub(crate) fn show_message(&self, message: impl Display, message_type: lsp_types::MessageType) {
        self.send_notification::<lsp_types::ShowMessageNotification>(
            lsp_types::ShowMessageParams {
                kind: message_type,
                message: message.to_string(),
            },
        );
    }

    pub(crate) fn show_warning_message(&self, message: impl Display) {
        self.show_message(message, lsp_types::MessageType::Warning);
    }

    pub(crate) fn show_error_message(&self, message: impl Display) {
        self.show_message(message, lsp_types::MessageType::Error);
    }

    pub(crate) fn send_partial_result<R>(
        &self,
        token: lsp_types::ProgressToken,
        partial_result: R::PartialResult,
    ) where
        R: lsp_types::RequestWithPartialResults,
    {
        self.send_notification::<lsp_types::ProgressNotification>(lsp_types::ProgressParams {
            token,
            value: serde_json::to_value(partial_result).expect("Partial result to be serializable"),
        });
    }

    pub(crate) fn retry(&self, request: lsp_server::Request) {
        self.main_loop_sender
            .send(Event::Action(Action::RetryRequest(request)))
            .unwrap();
    }

    pub(crate) fn queue_action(&self, action: Action) {
        self.main_loop_sender.send(Event::Action(action)).unwrap();
    }

    pub(crate) fn cancel(&self, session: &mut Session, id: RequestId) {
        let method_name = session.request_queue_mut().incoming_mut().cancel(&id);

        if let Some(method_name) = method_name {
            tracing::debug!("Cancelled request id={id} method={method_name}");
            let error = ResponseError {
                code: ErrorCode::RequestCanceled as i32,
                message: "request was cancelled by client".to_owned(),
                data: None,
            };

            if let Err(err) = self
                .client_sender
                .send(Message::Response(lsp_server::Response {
                    id,
                    response_result: Err(error),
                }))
            {
                tracing::error!(
                    "Failed to send cancellation response for request `{method_name}` because the client sender is closed: {err}",
                );
            }
        }
    }
}

#[expect(clippy::type_complexity)]
pub(crate) struct ClientResponseHandler(
    Box<dyn FnOnce(&Client, &mut Session, lsp_server::Response) + Send>,
);

impl ClientResponseHandler {
    pub(crate) fn new(
        handler: impl FnOnce(&Client, &mut Session, lsp_server::Response) + Send + 'static,
    ) -> Self {
        Self(Box::new(handler))
    }

    fn for_request<R>(response_handler: impl FnOnce(&Client, R::Result) + Send + 'static) -> Self
    where
        R: lsp_types::Request,
    {
        Self::new(
            move |client: &Client, _session: &mut Session, response: lsp_server::Response| {
                let _span =
                    tracing::debug_span!("client_response", id=%response.id, method = %R::METHOD)
                        .entered();

                match response.response_result {
                    Err(err) => {
                        tracing::error!(
                            "Got an error from the client (code {code}, method {method}): {message}",
                            code = err.code,
                            message = &err.message,
                            method = R::METHOD
                        );
                    }
                    Ok(response) => match serde_json::from_value(response) {
                        Ok(response) => response_handler(client, response),
                        Err(error) => {
                            tracing::error!(
                                "Failed to deserialize client response (method={method}): {error}",
                                method = R::METHOD
                            );
                        }
                    },
                }
            },
        )
    }

    pub(crate) fn handle_response(
        self,
        client: &Client,
        session: &mut Session,
        response: lsp_server::Response,
    ) {
        let handler = self.0;
        handler(client, session, response);
    }
}
