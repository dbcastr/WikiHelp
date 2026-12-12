// PreToolUse guard: blocks git writes and live-API test runs for every agent.
// Exit code 2 blocks the tool call and shows stderr to the agent.
let raw = "";
for await (const chunk of process.stdin) raw += chunk;

let cmd = "";
try {
  cmd = JSON.parse(raw)?.tool_input?.command ?? "";
} catch {
  process.exit(0);
}

const gitWrite =
  /\bgit(\s+-\S+(\s+\S+)?)*\s+(commit|push|add|merge|rebase|reset|checkout|switch|restore|stash|clean|cherry-pick|revert|tag|am|apply|rm|mv)\b/;
const liveApi = /--(include-)?ignored\b/;
const envFile = /(^|[\s"'\/\\])\.env(?!\.example)\b/;

if (gitWrite.test(cmd)) {
  console.error("Blocked: agents may not change git state. The user makes all commits. Read-only git (status/diff/log/show) is allowed.");
  process.exit(2);
}
if (liveApi.test(cmd)) {
  console.error("Blocked: live-API tests (--ignored) are run manually by the user only.");
  process.exit(2);
}
if (envFile.test(cmd)) {
  console.error("Blocked: .env holds API keys and must not be read or used by agents.");
  process.exit(2);
}
process.exit(0);
