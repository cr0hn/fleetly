// Isolated probe: requests a turn start, without provider credentials.
export default function (pi: any) {
  pi.on('mcp_notification', (event: any) => {
    if (event.server !== 'gateway-fixture' || event.method !== 'notifications/peer_message') return;
    pi.sendMessage({ customType: 'gateway.probe.mcp', content: event.params.content, display: true, attribution: 'agent' }, { triggerTurn: true });
  });
}
