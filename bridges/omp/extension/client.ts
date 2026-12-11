// HTTP client for the contract in docs/api.md (path prefix /v1).
// The installation token is only used by register; everything else carries the session token.
// Message text only ever travels in request bodies; it is never logged or put in argv.

export type Activity = "idle" | "busy" | "awaiting_approval" | "paused" | "unknown";
export type Mode = "accept" | "mailbox_only" | "closed";
export type ExecState = "running" | "awaiting_approval" | "succeeded" | "failed" | "cancelled" | "unknown";

export type Registration = {
  session_id: string;
  generation: number;
  session_token: string;
  activation: "automatic" | "manual";
  lease_ms: number;
  lease_expires_at: number;
  heartbeat_ms: number;
};

export type ClaimedMessage = {
  id: string;
  kind: "task" | "reply";
  from_session_id: string;
  from_alias: string;
  in_reply_to: string | null;
  captured: boolean;
  mode: "queue" | "steer";
  depth: number;
  text: string;
  attachments: unknown[];
  status?: "answered" | "declined"; // replies only
  reason?: string | null;
};
export type Claim = { message: ClaimedMessage; attempt: { id: string; verifier: string; expires_at: number } };
export type Attempt = { attempt_id: string; verifier: string };

export type Report =
  | { kind: "delivered"; turn: "exclusive" | "shared" }
  | { kind: "rejected"; transient: boolean; reason: string }
  | { kind: "unknown" }
  | { kind: "execution"; state: ExecState }
  | { kind: "captured"; text: string; state: "succeeded" | "failed" };

/** `retryable` comes from the server (docs/api.md section 6); network failures are synthesized as `unavailable`. */
export class GatewayError extends Error {
  constructor(
    readonly code: string,
    readonly status: number,
    readonly retryable: boolean,
    readonly retryAfterMs?: number,
    readonly detail?: string,
  ) {
    super(`gateway error ${code} (HTTP ${status})${detail ? `: ${detail}` : ""}`);
  }
}

const TLS_CODE = /^(UNABLE_TO_|SELF_SIGNED|DEPTH_ZERO|CERT_|ERR_TLS|ERR_SSL)/;

export class GatewayClient {
  constructor(
    private readonly cfg: { url: string; token: string; ca?: string },
    private readonly fetchImpl: typeof fetch = fetch,
  ) {}

  private async call<T>(name: string, body: object, bearer: string, signal?: AbortSignal, timeoutMs = 20_000): Promise<T | undefined> {
    const t = AbortSignal.timeout(timeoutMs);
    let res: Response;
    try {
      res = await this.fetchImpl(`${this.cfg.url.replace(/\/+$/, "")}/v1/${name}`, {
        method: "POST",
        headers: { authorization: `Bearer ${bearer}`, "content-type": "application/json" },
        body: JSON.stringify(body),
        signal: signal ? AbortSignal.any([signal, t]) : t,
        // Bun's fetch takes the extra CA here (bridge.ca_file), on top of the system trust store.
        ...(this.cfg.ca ? { tls: { ca: this.cfg.ca } } : {}),
      });
    } catch (e) {
      if (signal?.aborted) throw e;
      const code = String((e as { code?: unknown }).code ?? "");
      if (TLS_CODE.test(code)) {
        // Not transient: retrying cannot fix a certificate, only the configuration can.
        throw new GatewayError(
          "tls_error",
          0,
          false,
          undefined,
          `cannot verify the gateway's certificate (${code}): if it comes from a private CA, set bridge.ca_file (FLEETLY_BRIDGE_CA_FILE) to the CA's PEM file`,
        );
      }
      throw new GatewayError("unavailable", 0, true);
    }
    if (res.status === 204) return undefined;
    const data: unknown = await res.json().catch(() => ({}));
    if (!res.ok) {
      const err = (data as { error?: { code?: string; message?: string; retryable?: boolean; retry_after_ms?: number } }).error ?? {};
      throw new GatewayError(err.code ?? "unknown", res.status, err.retryable ?? res.status >= 500, err.retry_after_ms, err.message);
    }
    return data as T;
  }

  async register(body: { harness: "omp"; machine: string; alias: string; external_id: string; capabilities: string[] }): Promise<Registration> {
    return (await this.call<Registration>("register", body, this.cfg.token))!;
  }

  async heartbeat(tok: string, alias: string, activity: Activity): Promise<{ lease_expires_at: number; heartbeat_ms: number }> {
    return (await this.call<{ lease_expires_at: number; heartbeat_ms: number }>("heartbeat", { alias, activity }, tok))!;
  }

  async close(tok: string, signal?: AbortSignal): Promise<void> {
    await this.call("close", {}, tok, signal);
  }

  /** Long poll: resolves to undefined when the wait expires without work. */
  claim(tok: string, waitMs: number, activity: Activity, signal: AbortSignal): Promise<Claim | undefined> {
    return this.call<Claim>("claim", { wait_ms: waitMs, activity }, tok, signal, waitMs + 15_000);
  }

  async release(tok: string, a: Attempt, reason: string): Promise<void> {
    await this.call("release", { ...a, reason }, tok);
  }

  /** `repeated: true` means an earlier call already moved it: the harness must not be invoked again. */
  async beginDispatch(tok: string, a: Attempt): Promise<{ repeated: boolean }> {
    return (await this.call<{ repeated: boolean }>("begin_dispatch", a, tok))!;
  }

  /** event_id makes the report idempotent: retry the same id after a lost response. */
  async report(tok: string, a: Attempt, eventId: string, r: Report): Promise<{ delivery: string; execution: string | null; repeated: boolean }> {
    return (await this.call<{ delivery: string; execution: string | null; repeated: boolean }>("report", { ...a, event_id: eventId, ...r }, tok))!;
  }

  /** Agent tools (send_message, reply_message, ...): POST /v1/tools/<name> with the session token. */
  async tool<T = Record<string, unknown>>(tok: string, name: string, body: object): Promise<T> {
    return (await this.call<T>(`tools/${name}`, body, tok))!;
  }
}
