#!/bin/bash
# The job image's entrypoint as a Kelos Task (`docker build --target kelos-job`). Kelos runs
# `/kelos_entrypoint.sh <prompt>`, and the prompt is a MergeLoop job link. It installs the agent
# definition Kelos passes, as Kelos's own Codex image does, then runs the job from the link.
#
# The contract:
#   - $1: the job link, `<MERGELOOP_JOB_URL>/jobs/<token>`.
#   - MERGELOOP_JOB_URL: the orchestrator's URL as the pod reaches it. A link anywhere else is
#     refused before any network call: Kelos's generic webhook checks no signature, so whoever
#     can reach it can start a Task with any prompt.
#   - KELOS_AGENTS_MD: written to ~/.codex/AGENTS.md, which Codex reads as global instructions.
#   - KELOS_PLUGIN_DIR: each `<plugin>/skills/<skill>/SKILL.md` is copied to
#     ~/.codex/skills/<plugin>:<skill>.
#   - KELOS_MCP_SERVERS: `.mcp.json`-shaped JSON, appended to ~/.codex/config.toml.
#   - UID 61100, which the image sets: Kelos sets no user on the agent container.
# The PR's own code runs as the same user, so it can read all of the agent definition: it must
# hold no secret.
# A Task's model, effort, workspace setup command and credentials are not used: MergeLoop's job
# spec picks the model, and the job reaches it through MergeLoop's proxy.

set -euo pipefail

link="${1:-}"
base="${MERGELOOP_JOB_URL:-}"
while [ "${base%/}" != "$base" ]; do base="${base%/}"; done
if [ -z "$base" ]; then
  echo "kelos_entrypoint: MERGELOOP_JOB_URL is not set" >&2
  exit 2
fi
# The whole link must be the base, `/jobs/`, and one path segment for the token, so no other
# host, port, path or query gets past.
token="${link#"$base/jobs/"}"
if [ "$link" != "$base/jobs/$token" ] || ! [[ "$token" =~ ^[A-Za-z0-9_-]+$ ]]; then
  echo "kelos_entrypoint: refused a link that is not a job link under MERGELOOP_JOB_URL" >&2
  exit 2
fi

codex_home="${CODEX_HOME:-$HOME/.codex}"
mkdir -p "$codex_home"

if [ -n "${KELOS_AGENTS_MD:-}" ]; then
  printf '%s' "$KELOS_AGENTS_MD" >"$codex_home/AGENTS.md"
fi

# As Kelos's Codex entrypoint: two plugins may not install the same skill directory.
installed=""
if [ -n "${KELOS_PLUGIN_DIR:-}" ] && [ -d "$KELOS_PLUGIN_DIR" ]; then
  for plugindir in "$KELOS_PLUGIN_DIR"/*/; do
    [ -d "${plugindir}skills" ] || continue
    plugin=$(basename "$plugindir")
    for skilldir in "${plugindir}skills"/*/; do
      [ -f "${skilldir}SKILL.md" ] || continue
      skill=$(basename "$skilldir")
      target="$codex_home/skills/$plugin:$skill"
      case "$installed" in
        *$'\n'"$target"$'\n'*)
          echo "kelos_entrypoint: two plugins install $target" >&2
          exit 1
          ;;
      esac
      installed="$installed"$'\n'"$target"$'\n'
      rm -rf "$target"
      mkdir -p "$target"
      cp -R "${skilldir}." "$target/"
    done
  done
fi

# The same conversion as Kelos's Codex entrypoint, from `.mcp.json` to Codex's TOML.
if [ -n "${KELOS_MCP_SERVERS:-}" ]; then
  # shellcheck disable=SC2016 # JavaScript's template strings, not the shell's.
  node -e '
const cfg = JSON.parse(process.env.KELOS_MCP_SERVERS);
const servers = cfg.mcpServers || {};
let toml = "";
for (const [name, s] of Object.entries(servers)) {
  toml += `[mcp_servers.${JSON.stringify(name)}]\n`;
  if (s.command) toml += `command = ${JSON.stringify(s.command)}\n`;
  if (s.args && s.args.length) toml += `args = ${JSON.stringify(s.args)}\n`;
  if (s.url) toml += `url = ${JSON.stringify(s.url)}\n`;
  if (s.headers) {
    const h = Object.entries(s.headers).map(([k,v]) => `${JSON.stringify(k)} = ${JSON.stringify(v)}`).join(", ");
    toml += `http_headers = { ${h} }\n`;
  }
  if (s.env) {
    const e = Object.entries(s.env).map(([k,v]) => `${JSON.stringify(k)} = ${JSON.stringify(v)}`).join(", ");
    toml += `env = { ${e} }\n`;
  }
  toml += "\n";
}
process.stdout.write(toml);
' >>"$codex_home/config.toml"
fi

# Codex reads ~/.codex/config.toml, for the MCP servers, where elsewhere MergeLoop has it ignore
# the user's config. MergeLoop's own model and provider settings are flags, which win over it.
export MERGEPATROL_CODEX_USER_CONFIG=1
# Installed: the job has no use for them.
unset KELOS_AGENTS_MD KELOS_MCP_SERVERS
# Kelos puts no tini in front of a custom image. Under tini, the pod's SIGTERM stops the job and
# its agent, which ignore it as PID 1, and exited processes are reaped.
exec tini -g -- mergepatrol job --remote "$link"
