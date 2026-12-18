# GitHub

Use GitHub's hosted MCP for remote repository content, issues, pull requests and
workflow information. Keep ordinary local file and Git operations with the existing
native tools; do not route every local edit through the remote server.

The package contains connection configuration, not GitHub server code. It needs no
Docker or local Node process. The execution host needs network access and a user's
GitHub token under `GITHUB_TOKEN`. The manifest holds only the environment
reference. Installing the package does not configure an account or activate it.

Activate through the existing extension runtime after configuring the connection.
Discover tools through the native MCP catalog, read the selected schema, and invoke
the advertised operation. Tool availability and repository access depend on the
actual server and account; the package does not invent a fixed tool list.

Start from the named repository and relevant file, issue or workflow. Request the
needed page or range rather than listing every resource. Preserve repository, path
and revision when describing code; retain the actual issue or PR URL for follow-up.
Read a failure's relevant job output instead of repeatedly downloading all logs.
Keep pending and completed remote actions distinct and return the real result.

The product connection UI can later bind the same server to its credential store;
this initial package uses the existing environment-reference path and does not add
another credential database or claim a one-click OAuth flow.

Upstream: https://github.com/github/github-mcp-server
Hosted endpoint: https://api.githubcopilot.com/mcp/
Server documentation: https://github.com/github/github-mcp-server/blob/main/docs/remote-server.md
