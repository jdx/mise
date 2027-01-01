import { bindings, defineConfig, exports } from "cf/config";
import * as entrypoint from "./worker.js" with { type: "cf-worker" };

export default defineConfig(({ mode }) => ({
  worker: {
    name: "mise-bootstrap-relay",
    compatibilityDate: "2026-12-01",
    entrypoint,
    exports: { Room: exports.durableObject({ storage: "sqlite" }) },
    env: {
      ...(mode === "hosted"
        ? {
            IROH_SERVICES_API_SECRET: bindings.secret(),
            IROH_RELAY_URL: bindings.secret(),
          }
        : {}),
      ROOMS: bindings.durableObject({
        worker: "mise-bootstrap-relay",
        exportName: "Room",
      }),
    },
  },
}));
