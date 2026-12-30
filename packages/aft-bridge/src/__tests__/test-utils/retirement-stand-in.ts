import type { BindIdentity, RouteHandle, SubcClient } from "@cortexkit/subc-client";

/** An authenticated service connection, with the control and tool replies kept separate. */
export class RetirementStandIn {
  readonly catalogRequests: (string | undefined)[] = [];
  readonly binds: BindIdentity[] = [];
  readonly requests: unknown[] = [];
  closed = false;
  beforeCatalog?: () => Promise<void>;
  bindError?: Error;
  requestError?: Error;

  constructor(readonly version?: string) {}

  asClient(): SubcClient {
    return this as unknown as SubcClient;
  }

  async catalogList(module?: string) {
    this.catalogRequests.push(module);
    await this.beforeCatalog?.();
    return [{ module_id: "aft", module_version: this.version }];
  }

  async routeOpen(_target: unknown, identity: BindIdentity): Promise<RouteHandle> {
    this.binds.push(identity);
    if (this.bindError) throw this.bindError;
    return { channel: this.binds.length, epoch: this.binds.length } as RouteHandle;
  }

  async request(_route: RouteHandle, body: unknown) {
    this.requests.push(body);
    if (this.requestError) throw this.requestError;
    return { structuredContent: { success: true, text: "service" } };
  }

  async closeRouteChannel() {}

  close() {
    this.closed = true;
  }
}
