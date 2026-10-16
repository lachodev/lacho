import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

export const ROOT = path.resolve(__dirname, "../..");
export const CONFIG_CRATE_DIR = path.join(ROOT, "crates/lacho-config");
export const ORCH_PROTOCOL_CRATE_DIR = path.join(ROOT, "crates/lacho-orch-protocol");
export const HOST_DIR = path.join(ROOT, "host");
export const CONTROL_DIR = path.join(ROOT, "control");
export const EDGE_DIR = path.join(ROOT, "edge");
export const JS_DIR = path.join(ROOT, "runtime/js");
export const FIXTURE_APP = path.join(JS_DIR, "test/fixtures/express-app");
export const FIXTURE_PG_APP = path.join(JS_DIR, "test/fixtures/pg-app");
export const FIXTURE_PRISMA_PG_APP = path.join(JS_DIR, "test/fixtures/prisma-pg-app");
export const FIXTURE_SPA_APP = path.join(JS_DIR, "test/fixtures/express-spa-app");
export const FIXTURE_HONO_APP = path.join(JS_DIR, "test/fixtures/hono-app");
export const FIXTURE_FASTIFY_APP = path.join(JS_DIR, "test/fixtures/fastify-app");
export const FIXTURE_NUXT_APP = path.join(JS_DIR, "test/fixtures/nuxt-coverage");
export const FIXTURE_ASTRO_APP = path.join(JS_DIR, "test/fixtures/astro-coverage");
export const FIXTURE_KOA_APP = path.join(JS_DIR, "test/fixtures/koa-app");
export const FIXTURE_SVELTEKIT_APP = path.join(JS_DIR, "test/fixtures/sveltekit-coverage");
export const FIXTURE_NESTJS_APP = path.join(JS_DIR, "test/fixtures/nestjs-app");
export const FIXTURE_REMIX_APP = path.join(JS_DIR, "test/fixtures/remix-coverage");
export const FIXTURE_NEXT_EXPORT_APP = path.join(JS_DIR, "test/fixtures/next-export-coverage");
export const FIXTURE_NEXT_PAGES_APP = path.join(JS_DIR, "test/fixtures/next-pages-coverage");
export const FIXTURE_NEXT_APP_APP = path.join(JS_DIR, "test/fixtures/next-app-coverage");
export const FIXTURE_WEBCRYPTO_APP = path.join(JS_DIR, "test/fixtures/webcrypto-app");
export const FIXTURE_ASYNC_IO_APP = path.join(JS_DIR, "test/fixtures/async-io-app");
export const FIXTURE_HTTP_BODY_TYPES_APP = path.join(
  JS_DIR,
  "test/fixtures/http-body-types-app",
);
export const FIXTURE_HEADERS_OAUTH_APP = path.join(
  JS_DIR,
  "test/fixtures/headers-oauth-app",
);
export const FIXTURE_BIND_ARENA_REPRO_APP = path.join(
  JS_DIR,
  "test/fixtures/bind-arena-repro-app",
);
export const FIXTURE_BOOT_OBJECT_TRAP_APP = path.join(
  JS_DIR,
  "test/fixtures/boot-object-trap-app",
);
export const FIXTURE_BOOT_THROW_NULL_APP = path.join(
  JS_DIR,
  "test/fixtures/boot-throw-null-app",
);
export const FIXTURE_BOOT_REJECT_NULL_APP = path.join(
  JS_DIR,
  "test/fixtures/boot-reject-null-app",
);
export const FIXTURE_BOOT_UNHANDLED_REJECT_APP = path.join(
  JS_DIR,
  "test/fixtures/boot-unhandled-reject-app",
);
export const FIXTURE_BOOT_ASYNC_THROW_APP = path.join(
  JS_DIR,
  "test/fixtures/boot-async-throw-app",
);
export const JAVY_RUNTIME_WASM = path.join(ROOT, ".toolchain/javy.wasm");
export const JAVY_BINARY = path.join(ROOT, ".toolchain/javy");
export const SQLITE_WASM = path.join(ROOT, ".toolchain/lacho-sqlite.wasm");
export const POSTGRES_WASM = path.join(ROOT, ".toolchain/lacho-postgres.wasm");
export const VALKEY_WASM = path.join(ROOT, ".toolchain/lacho-valkey.wasm");
export const APP_DYN_WASM = path.join(JS_DIR, "dist/app-dyn.wasm");
export const SPA_APP_DYN_WASM = path.join(JS_DIR, "dist/express-spa-app/app-dyn.wasm");
export const HONO_APP_DYN_WASM = path.join(JS_DIR, "dist/hono-app/app-dyn.wasm");
export const FASTIFY_APP_DYN_WASM = path.join(JS_DIR, "dist/fastify-app/app-dyn.wasm");
export const NUXT_APP_DYN_WASM = path.join(JS_DIR, "dist/nuxt-coverage/app-dyn.wasm");
export const ASTRO_APP_DYN_WASM = path.join(JS_DIR, "dist/astro-coverage/app-dyn.wasm");
export const KOA_APP_DYN_WASM = path.join(JS_DIR, "dist/koa-app/app-dyn.wasm");
export const SVELTEKIT_APP_DYN_WASM = path.join(JS_DIR, "dist/sveltekit-coverage/app-dyn.wasm");
export const NESTJS_APP_DYN_WASM = path.join(JS_DIR, "dist/nestjs-app/app-dyn.wasm");
export const REMIX_APP_DYN_WASM = path.join(JS_DIR, "dist/remix-coverage/app-dyn.wasm");
export const NEXT_EXPORT_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/next-export-coverage/app-dyn.wasm",
);
export const NEXT_PAGES_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/next-pages-coverage/app-dyn.wasm",
);
export const NEXT_APP_APP_DYN_WASM = path.join(JS_DIR, "dist/next-app-coverage/app-dyn.wasm");
export const NEXT_APP_STANDALONE_DYN_WASM = path.join(
  JS_DIR,
  "dist/next-app-standalone/app-dyn.wasm",
);
export const WEBCRYPTO_APP_DYN_WASM = path.join(JS_DIR, "dist/webcrypto-app/app-dyn.wasm");
export const ASYNC_IO_APP_DYN_WASM = path.join(JS_DIR, "dist/async-io-app/app-dyn.wasm");
export const HTTP_BODY_TYPES_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/http-body-types-app/app-dyn.wasm",
);
export const HEADERS_OAUTH_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/headers-oauth-app/app-dyn.wasm",
);
export const BIND_ARENA_REPRO_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/bind-arena-repro-app/app-dyn.wasm",
);
export const BOOT_OBJECT_TRAP_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/boot-object-trap-app/app-dyn.wasm",
);
export const BOOT_THROW_NULL_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/boot-throw-null-app/app-dyn.wasm",
);
export const BOOT_REJECT_NULL_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/boot-reject-null-app/app-dyn.wasm",
);
export const BOOT_UNHANDLED_REJECT_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/boot-unhandled-reject-app/app-dyn.wasm",
);
export const BOOT_ASYNC_THROW_APP_DYN_WASM = path.join(
  JS_DIR,
  "dist/boot-async-throw-app/app-dyn.wasm",
);
export const FIXTURE_NODE_COMPAT_APP = path.join(JS_DIR, "test/node-compat/compat");
export const NODE_COMPAT_APP_DYN_WASM = path.join(JS_DIR, "dist/compat/app-dyn.wasm");
export const WORK_ROOT = path.join(ROOT, "test/.work");
/** Pinned Umami sample app for Next control/host functional tests. */
export const UMAMI_TAG = "v3.3.1";
export const UMAMI_CACHE_DIR = path.join(ROOT, "test/.cache/umami");
/** Pinned Formbricks (Next turbopack monorepo) for Chromium control/host tests. */
export const FORMBRICKS_TAG = "6.0.0";
export const FORMBRICKS_CACHE_DIR = path.join(ROOT, "test/.cache/formbricks");

export const HOST_URL = "http://127.0.0.1:8080";
export const CONTROL_URL = "http://127.0.0.1:3001";
export const POSTGRES_LISTEN = "127.0.0.1:55432";
export const ADDON_GW_HTTP = "http://127.0.0.1:55433";
export const API_URL = "http://127.0.0.1:8787";
export const EDGE_URL = "http://127.0.0.1:9090";
/** Shared HMAC secret for scoped keys — control + lacho-api. */
export const TEST_API_KEY_SECRET = "test-api-key-secret-change-me";
/** Platform Bearer in control TOML `platform_key`; not an org token. */
export const TEST_PLATFORM_ORG_KEY = "lacho_test_platform_org_key_bbbb";
/** Shared by control/host/edge Socket.IO orch workers. */
export const ORCH_TOKEN = "test-orch-token";
export const EDGE_PUBLIC_BASE = "localhost";
