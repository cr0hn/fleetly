//! MCP negotiation experiment; it does not implement the gateway.

#[cfg(test)]
mod tests {
    use rmcp::{ServerHandler, ServiceExt};

    #[derive(Clone)]
    struct Probe;
    impl ServerHandler for Probe {}

    #[tokio::test]
    async fn client_and_server_negotiate_mcp() {
        let (server_io, client_io) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let service = Probe.serve(server_io).await.expect("server negotiation");
            service.waiting().await.expect("server end");
        });
        let client = ().serve(client_io).await.expect("client negotiation");
        assert!(client.peer_info().is_some(), "the server announces its info");
        client.cancel().await.expect("client shutdown");
        server.await.expect("server task");
    }
}
