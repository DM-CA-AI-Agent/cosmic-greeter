// Copyright 2024 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use super::{Message, SocketState};
use futures::channel::mpsc::UnboundedSender;
use greetd_ipc::codec::TokioCodec;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::fl;

/// Convert greetd error descriptions to user-friendly localized messages
fn greetd_error_to_message(error_type: greetd_ipc::ErrorType, description: &str) -> String {
    use greetd_ipc::ErrorType;

    match error_type {
        ErrorType::AuthError => {
            // For authentication errors, check description for specific error types
            if description.contains("PERM_DENIED") {
                fl!("auth-error-denied")
            } else if description.contains("MAXTRIES") {
                fl!("auth-error-maxtries")
            } else if description.contains("ACCT_EXPIRED") || description.contains("USER_UNKNOWN") {
                fl!("auth-error-account")
            } else {
                fl!("auth-error-credentials")
            }
        }
        ErrorType::Error => {
            // For generic errors, show a generic message
            fl!("auth-error-default")
        }
    }
}

/// Talks to greetd: sends what arrives on `requests`, and reports the answers.
pub async fn run(
    sender: UnboundedSender<Message>,
    mut requests: mpsc::UnboundedReceiver<greetd_ipc::Request>,
) {
    let send = |message| _ = sender.unbounded_send(message);

    let Some(socket_path) = std::env::var_os("GREETD_SOCK") else {
        tracing::error!("GREETD_SOCK environment not set");
        send(Message::Socket(SocketState::NotSet));
        return;
    };

    let mut interval = tokio::time::interval(Duration::from_secs(1));

    loop {
        send(Message::Reconnect);

        let mut stream = match UnixStream::connect(&socket_path).await {
            Ok(stream) => stream,
            Err(why) => {
                tracing::error!("greetd IPC socket connection failed: {why:?}");
                send(Message::Socket(SocketState::Error(Arc::new(why))));
                return;
            }
        };

        send(Message::Socket(SocketState::Open));

        while let Some(request) = requests.recv().await {
            if let Err(why) = request.write_to(&mut stream).await {
                tracing::error!("error writing to GREETD_SOCK stream: {why:?}");
                break;
            }

            match greetd_ipc::Response::read_from(&mut stream).await {
                Ok(response) => {
                    match response {
                        greetd_ipc::Response::AuthMessage {
                            auth_message_type,
                            auth_message,
                        } => match auth_message_type {
                            greetd_ipc::AuthMessageType::Secret => {
                                send(Message::Question {
                                    text: auth_message,
                                    secret: true,
                                });
                            }
                            greetd_ipc::AuthMessageType::Visible => {
                                send(Message::Question {
                                    text: auth_message,
                                    secret: false,
                                });
                            }
                            greetd_ipc::AuthMessageType::Info => {
                                // PAM_TEXT_INFO: forward informational messages
                                // without interrupting authentication.
                                send(Message::AuthInfo(auth_message));
                            }
                            greetd_ipc::AuthMessageType::Error => {
                                // PAM_ERROR_MSG: a failed attempt, not a dead session.
                                send(Message::AuthError(auth_message));
                            }
                        },
                        greetd_ipc::Response::Error {
                            error_type,
                            description,
                        } => {
                            match request {
                                greetd_ipc::Request::CancelSession => {
                                    // Do not send errors for cancel session to gui
                                    tracing::warn!(
                                        "error while cancelling session: {}",
                                        description
                                    );

                                    // Reconnect to socket
                                    break;
                                }
                                _ => {
                                    send(Message::Error(greetd_error_to_message(
                                        error_type,
                                        &description,
                                    )));
                                }
                            }
                        }
                        greetd_ipc::Response::Success => match request {
                            greetd_ipc::Request::CreateSession { .. } => {
                                // User has no auth required, proceed to login
                                send(Message::Login);
                            }
                            greetd_ipc::Request::PostAuthMessageResponse { .. } => {
                                // All auth is completed, proceed to login
                                send(Message::Login);
                            }
                            greetd_ipc::Request::StartSession { .. } => {
                                // Session has been started, exit greeter
                                send(Message::Exit);
                            }
                            greetd_ipc::Request::CancelSession => {
                                tracing::info!("greetd IPC session canceled");
                                // Reconnect to socket
                                break;
                            }
                        },
                    }
                }
                Err(err) => {
                    tracing::error!("failed to read socket: {:?}", err);
                    break;
                }
            }
        }

        if sender.is_closed() {
            return;
        }
        tracing::info!("reconnecting to greetd IPC socket");
        interval.tick().await;
    }
}
