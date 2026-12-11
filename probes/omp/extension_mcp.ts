// Isolated probe: turns a notification into a message, without starting turns.
export default function (pi: any) {
  pi.on('mcp_notification', (event: any) => {
    if (event.server !== 'gateway-fixture' || event.method !== 'notifications/peer_message') return;
    pi.sendMessage({ customType: 'gateway.probe.mcp', content: event.params.content, display: true, attribution: 'agent' }, { triggerTurn: false });
  });
}
