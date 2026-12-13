import { cloudflareTest } from "@cloudflare/vitest-pool-workers";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [
    cloudflareTest({
      wrangler: { configPath: "./wrangler.toml" },
      // Fake OIDC issuer; tests answer these URLs by stubbing fetch. Small cap so the cap test is cheap.
      miniflare: {
        bindings: {
          GOOGLE_CLIENT_ID: "test-client",
          GOOGLE_CLIENT_SECRET: "test-secret",
          GOOGLE_AUTH_URL: "https://issuer.test/auth",
          GOOGLE_TOKEN_URL: "https://issuer.test/token",
          GOOGLE_JWKS_URL: "https://issuer.test/jwks",
          GOOGLE_ISSUER: "https://issuer.test",
          GITHUB_CLIENT_ID: "gh-client",
          GITHUB_CLIENT_SECRET: "gh-secret",
          GITHUB_AUTH_URL: "https://github.test/login/oauth/authorize",
          GITHUB_TOKEN_URL: "https://github.test/login/oauth/access_token",
          GITHUB_USER_URL: "https://github.test/user",
          TRAFFIC_CAP_BYTES: "4096",
          ACCOUNT_ID_KEY: "test-account-id-key",
        },
      },
    }),
  ],
});
