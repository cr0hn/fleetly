// Isolated probe: inserts a message without starting a model turn.
export default function (pi: any) {
  pi.on('session_start', async (_event: unknown, ctx: any) => {
    pi.sendMessage({ customType: 'gateway.probe', content: 'gateway-synthetic-marker', display: true, attribution: 'agent' }, { triggerTurn: false });
  });
}
