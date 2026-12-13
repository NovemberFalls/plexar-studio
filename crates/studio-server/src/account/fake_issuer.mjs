// Test-only fake OIDC issuer for account::tests (never used by Studio itself).
// Serves /jwks and /token; the auth "code" is "<sub>.<nonce>", so the test can
// pick the Google subject. Prints the port it listens on, then serves forever.
import { createServer } from "node:http";
import { generateKeyPairSync, createSign } from "node:crypto";

const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
const jwk = { ...publicKey.export({ format: "jwk" }), kid: "k1", alg: "RS256", use: "sig" };
const b64u = (b) => Buffer.from(b).toString("base64url");

function idToken(sub, nonce) {
  const h = b64u(JSON.stringify({ alg: "RS256", kid: "k1", typ: "JWT" }));
  const p = b64u(JSON.stringify({ iss: "https://issuer.test", aud: "test-client", sub, nonce, exp: Math.floor(Date.now() / 1000) + 300 }));
  const sig = createSign("RSA-SHA256").update(`${h}.${p}`).sign(privateKey);
  return `${h}.${p}.${b64u(sig)}`;
}

const server = createServer((req, res) => {
  let body = "";
  req.on("data", (c) => (body += c));
  req.on("end", () => {
    res.setHeader("Content-Type", "application/json");
    if (req.url.startsWith("/jwks")) return res.end(JSON.stringify({ keys: [jwk] }));
    if (req.url.startsWith("/token")) {
      const code = new URLSearchParams(body).get("code") ?? "";
      const dot = code.indexOf(".");
      return res.end(JSON.stringify({ id_token: idToken(code.slice(0, dot), code.slice(dot + 1)) }));
    }
    res.statusCode = 404;
    res.end("{}");
  });
});
server.listen(0, "127.0.0.1", () => console.log(server.address().port));
