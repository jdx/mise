addEventListener("fetch", (event) => {
  event.respondWith(handleRequest(event.request));
});

const INSTALLER = "https://mise.jdx.dev/install.sh";

// Each part ends up in a shell script, so only characters that mean nothing to
// a shell are let through. A leading "-" would make a value look like a flag.
const OWNER = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$/;
const REPO = /^(?!\.{1,2}$)[A-Za-z0-9_.][A-Za-z0-9_.-]{0,99}$/;
const REF_OR_ROLE = /^[A-Za-z0-9_.][A-Za-z0-9_.-]{0,99}$/;

// What `/gh/OWNER/REPO[@REF][/ROLE]` stands for, as the line that gives the
// installer its arguments; null for any other path. Nothing is fetched from the
// repository here: mise does that on the machine, and asks before it runs it.
// --prompt-vars lets it ask for what the repository leaves open, such as the
// machine's name. "$@" keeps what was given after `sh -s --`.
function bootstrapArguments(path) {
  const [owner, repoAndRef, role, ...rest] = path
    .slice("/gh/".length)
    .replace(/\/$/, "")
    .split("/");
  if (repoAndRef === undefined || rest.length > 0) return null;
  const at = repoAndRef.indexOf("@");
  const repo = at === -1 ? repoAndRef : repoAndRef.slice(0, at);
  const ref = at === -1 ? undefined : repoAndRef.slice(at + 1);
  if (!OWNER.test(owner) || !REPO.test(repo)) return null;
  if (ref !== undefined && !REF_OR_ROLE.test(ref)) return null;
  if (role !== undefined && !REF_OR_ROLE.test(role)) return null;
  const env = role === undefined ? "" : ` -E '${role}'`;
  return `set -- bootstrap --review --prompt-vars --from '${owner}/${repoAndRef}'${env} "$@"\n`;
}

// An error whose body is a script, because `curl | sh` runs it when curl was
// not told to fail. `message` is fixed text, never part of the request.
function scriptError(status, message) {
  return new Response(`echo "mise.run: ${message}" >&2\nexit 1\n`, {
    status,
    headers: { "content-type": "text/plain", "cache-control": "no-store" },
  });
}

async function handleBootstrap(request, path) {
  const args = bootstrapArguments(path);
  if (args === null) {
    return scriptError(
      404,
      "use https://mise.run/gh/OWNER/REPO, OWNER/REPO@REF or OWNER/REPO/ROLE",
    );
  }
  if (/PowerShell/i.test(request.headers.get("user-agent") || "")) {
    return new Response("mise.run/gh has no PowerShell installer yet\n", {
      status: 400,
      headers: { "content-type": "text/plain", "cache-control": "no-store" },
    });
  }
  let installer;
  try {
    const response = await fetch(INSTALLER);
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    installer = await response.text();
  } catch {
    return scriptError(502, "could not get the mise installer, try again");
  }
  return new Response(args + installer, {
    headers: {
      "content-type": "text/plain",
      "cache-control": "public, max-age=300, s-maxage=300",
      "x-content-type-options": "nosniff",
    },
  });
}

async function handleRequest(request) {
  async function MethodNotAllowed(request) {
    return new Response(`Method ${request.method} not allowed.`, {
      status: 405,
      headers: {
        Allow: "GET",
      },
    });
  }
  // Only GET requests work with this proxy.
  if (request.method !== "GET") return MethodNotAllowed(request);

  const url = new URL(request.url);
  const path = url.pathname;

  if (path.startsWith("/gh/")) return handleBootstrap(request, path);

  let targetUrl;

  // Route based on path
  switch (path) {
    case "/":
      targetUrl = INSTALLER;
      break;
    case "/zsh":
      targetUrl = "https://mise.jdx.dev/mise.run/zsh";
      break;
    case "/bash":
      targetUrl = "https://mise.jdx.dev/mise.run/bash";
      break;
    case "/powershell":
    case "/pwsh":
      targetUrl = "https://mise.jdx.dev/install.ps1";
      break;
    case "/fish":
      targetUrl = "https://mise.jdx.dev/mise.run/fish";
      break;
    default:
      return new Response("Not found", { status: 404 });
  }

  const r = await fetch(targetUrl);
  const response = new Response(r.body, r);
  response.headers.set(
    "cache-control",
    "public, max-age=3600, s-maxage=3600, immutable",
  );
  response.headers.set("content-type", "text/plain");
  return response;
}
