//! Protocol probe between simulated endpoints, not a real Claude adapter.

#[cfg(test)]
mod tests {
    use rmcp::{
        ClientHandler, RoleClient, RoleServer, ServerHandler, ServiceExt,
        model::{
            ClientConfig, CustomNotification, ExperimentalCapabilities, ProtocolVersion,
            ServerCapabilities, ServerConfig, ServerNotification,
        },
        service::NotificationContext,
    };
    use serde_json::json;
    use std::{borrow::Cow, sync::Arc, time::Duration};
    use tokio::sync::{Mutex, Notify};

    struct Channel;
    impl ServerHandler for Channel {
        fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
            Cow::Borrowed(&[ProtocolVersion::V_2025_11_25])
        }
        fn get_info(&self) -> ServerConfig {
            let mut capabilities = ServerCapabilities::default();
            let mut experimental = ExperimentalCapabilities::new();
            experimental.insert("claude/channel".into(), Default::default());
            capabilities.experimental = Some(experimental);
            ServerConfig::new(capabilities).with_protocol_version(ProtocolVersion::V_2025_11_25)
        }
        async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
            context
                .peer
                .send_notification(ServerNotification::CustomNotification(
                    CustomNotification::new(
                        "notifications/claude/channel",
                        Some(json!({
                            "content":"synthetic test", "meta":{"message_id":"probe_1"}
                        })),
                    ),
                ))
                .await
                .expect("notification");
        }
    }

    struct FakeClient {
        signal: Arc<Notify>,
        payload: Arc<Mutex<Option<CustomNotification>>>,
    }
    impl ClientHandler for FakeClient {
        fn get_info(&self) -> ClientConfig {
            let mut config = ClientConfig::default();
            config.protocol_version = ProtocolVersion::V_2025_11_25;
            config
        }
        async fn on_custom_notification(
            &self,
            message: CustomNotification,
            _context: NotificationContext<RoleClient>,
        ) {
            *self.payload.lock().await = Some(message);
            self.signal.notify_one();
        }
    }

    #[tokio::test]
    async fn capability_and_custom_event_with_rmcp() {
        let (server_io, client_io) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            Channel
                .serve(server_io)
                .await
                .expect("server")
                .waiting()
                .await
                .expect("server shutdown");
        });
        let signal = Arc::new(Notify::new());
        let payload = Arc::new(Mutex::new(None));
        let client = FakeClient {
            signal: signal.clone(),
            payload: payload.clone(),
        }
        .serve(client_io)
        .await
        .expect("simulated client");
        let info = client.peer_info().expect("server info");
        assert_eq!(info.protocol_version, ProtocolVersion::V_2025_11_25);
        assert!(
            info.capabilities
                .experimental
                .as_ref()
                .unwrap()
                .contains_key("claude/channel")
        );
        tokio::time::timeout(Duration::from_secs(3), signal.notified())
            .await
            .expect("wait");
        let received = payload.lock().await.take().expect("event");
        assert_eq!(received.method, "notifications/claude/channel");
        assert_eq!(received.params.unwrap()["meta"]["message_id"], "probe_1");
        client.cancel().await.expect("client shutdown");
        server.await.expect("server task");
    }
}
