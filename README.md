# Conversation Search

Find and resume past AI coding conversations using smart hybrid extraction and JIT indexing. Supports **Claude Code**, **OpenCode**, and **Codex CLI** — search across all your AI conversations from a single tool.

## Features

- **Multi-Source Support**: Search across Claude Code, OpenCode, and Codex CLI conversations
- **Session Resumption**: Get exact commands to resume past conversations
- **Unified CLI**: Single `ai-conversation-search` command with intuitive subcommands
- **Calendar Date Filtering**: Intuitive `--date yesterday`, `--since`, `--until` parameters
- **Smart Extraction**: Hybrid indexing (full user content + smart assistant extraction)
- **Index Status**: `status` command to check index health and coverage
- **Session Grouping**: Group search results by session with `--group-by-session`
- **Exact Match**: `--exact` flag for precise phrase matching
- **Background Auto-Indexing**: Automatic background indexing with TTL-based cooldown (no CLI blocking)
- **Local Timezone Display**: All timestamps shown in your local time
- **Meta-Conversation Filtering**: Automatically excludes search tool usage from results
- **Progressive Exploration**: Simple search → broader search → manual exploration
- **Conversation Context**: Expand context incrementally around any message
- **Claude Code Skill**: Integrated Skill that outputs session resumption commands
- **Skill Trigger Hook**: Plugin-bundled UserPromptSubmit hook that deterministically reminds Claude to use the skill when a prompt contains a session UUID
- **Multi-Project Support**: Works across all your AI coding projects

## Quick Start

### Installation via Claude Code Plugin (Recommended)

Install the complete plugin (skill + CLI tool instructions) directly in Claude Code:

```bash
# Add this repo's marketplace
/plugin marketplace add yoshi47/ai-conversation-search

# Install the plugin
/plugin install conversation-search
```

Then follow the installation instructions shown by Claude to install the CLI tool and initialize the database.

### Installation for Codex CLI / OpenCode

Only the Claude Code plugin puts the CLI on `PATH`. For Codex CLI and OpenCode, first install the
CLI wrapper and initialize the database:

```bash
mkdir -p ~/.local/bin
curl -fsSL "https://github.com/yoshi47/ai-conversation-search/releases/latest/download/ai-conversation-search-wrapper" \
    -o ~/.local/bin/ai-conversation-search && chmod +x ~/.local/bin/ai-conversation-search
ai-conversation-search init   # needs ~/.local/bin on PATH; downloads the binary on first run
```

Then add the skill:

**Codex CLI** — this repo's marketplace works as a Codex plugin marketplace:

```bash
codex plugin marketplace add yoshi47/ai-conversation-search
codex plugin add conversation-search@ai-conversation-search
```

Codex also runs the plugin's hooks and asks you to trust them on first use. Trusting them enables
background indexing after each turn and a reminder that triggers the skill when a prompt contains a
session UUID (needs `jq`). The indexing hook does nothing until the CLI has been run once (it only
uses an already-downloaded binary), so install the CLI first. Left untrusted, the skill still works:
`search` indexes on its own.

**OpenCode** (v2) — add the skill catalog to `opencode.json(c)`:

```jsonc
{
  "skills": ["https://raw.githubusercontent.com/yoshi47/ai-conversation-search/main/skills/"]
}
```

OpenCode caches the skill and refreshes it when `version` in `skills/index.json` changes (bumped by `scripts/bump-version.sh`).

### Manual Installation

#### 1. Install CLI Tool

Download the wrapper script, which automatically manages the platform-specific
binary (download, cache, and version tracking):

```bash
mkdir -p ~/.local/bin
curl -fsSL "https://github.com/yoshi47/ai-conversation-search/releases/latest/download/ai-conversation-search-wrapper" \
    -o ~/.local/bin/ai-conversation-search && chmod +x ~/.local/bin/ai-conversation-search

# Make sure ~/.local/bin is in your PATH
export PATH="$HOME/.local/bin:$PATH"

# First run downloads the Rust binary automatically
ai-conversation-search --version
```

The wrapper also provides interactive features (`pick`, `setup-hooks`) that are
not available in the standalone binary.

Or build from source (core CLI only — `pick` and `setup-hooks` require the wrapper):
```bash
cargo install --git https://github.com/yoshi47/ai-conversation-search
```

#### 2. Initialize Database

```bash
ai-conversation-search init
```

This creates the database and indexes your last 7 days of conversations from all supported sources (Claude Code, OpenCode, Codex CLI).

#### 3. Install Skill (Optional)

```bash
mkdir -p ~/.claude/skills/conversation-search
cp skills/conversation-search/* ~/.claude/skills/conversation-search/
```

### Basic Usage

```bash
# Search for conversations (shows session ID and resume commands)
ai-conversation-search search "authentication bug"

# Search with calendar date filters
ai-conversation-search search "react hooks" --date yesterday
ai-conversation-search search "auth" --since 2025-11-10 --until 2025-11-13

# List conversations by date
ai-conversation-search list --date yesterday
ai-conversation-search list --since "2025-11-01"

# Traditional relative time filters still work
ai-conversation-search search "query" --days 30

# Filter by source
ai-conversation-search search "query" --source opencode
ai-conversation-search list --source codex --days 7

# Get resume commands for a specific message
ai-conversation-search resume <MESSAGE_UUID>
```

### Using with Claude Code Skill

Once installed, ask Claude:

**Topic-based queries:**
- "Find that conversation where we discussed authentication"
- "Locate the conversation about React hooks"
- "What did we talk about regarding the database?"

**Temporal queries:**
- "What did we work on yesterday?"
- "Summarize today's conversations"
- "Show me this week's work"

**Hybrid queries:**
- "Find yesterday's authentication work"
- "Show recent Redis discussions"

**Auto-Installation & Upgrade**: If the CLI tool isn't installed, the skill will automatically install it, then initialize the database. If a newer version is available, it auto-upgrades. In most cases, everything "just works" after installing the plugin!

Claude will show you the session ID, project path, and exact commands to resume the conversation.

## Command Reference

### `ai-conversation-search init`
Initialize database and perform initial indexing
```bash
ai-conversation-search init [--days 7] [--no-extract] [--force]
```

### `ai-conversation-search index`
JIT index conversations (instant, no AI calls)
```bash
ai-conversation-search index [--days N] [--all] [--no-extract]
```

**Note**: Indexing runs automatically in the background. Run `index` manually if results seem stale.

### `ai-conversation-search search`
Search conversations with flexible date filtering
```bash
# Traditional relative time
ai-conversation-search search "query" [--days N] [--project PATH] [--source SOURCE] [--content] [--json]

# Calendar date filtering
ai-conversation-search search "query" --date yesterday [--json]
ai-conversation-search search "query" --date 2025-11-13 [--json]
ai-conversation-search search "query" --since 2025-11-10 --until 2025-11-13 [--json]

# Date formats: YYYY-MM-DD, "yesterday", "today"
# Note: --days cannot be combined with --date/--since/--until

# Exact phrase matching
ai-conversation-search search "query" --exact

# Hide hits on rewound-away branches (kept by default with is_abandoned:true)
ai-conversation-search search "query" --active-only

# Group results by session
ai-conversation-search search "query" --group-by-session

# Filter by source (claude_code, opencode, codex)
ai-conversation-search search "query" --source opencode --json
```

### `ai-conversation-search status`
Check index health and coverage
```bash
ai-conversation-search status [--json]
```

### `ai-conversation-search context`
Get context around a specific message
```bash
ai-conversation-search context MESSAGE_UUID [--depth 5] [--content] [--json]
```

### `ai-conversation-search list`
List recent conversations with calendar date support
```bash
# Traditional relative time
ai-conversation-search list [--days 7] [--limit 20] [--project PATH] [--repo REPO] [--here] [--exclude-project STR]... [--exclude-repo STR]... [--source SOURCE] [--json]

# Calendar date filtering
ai-conversation-search list --date yesterday [--json]
ai-conversation-search list --since 2025-11-10 --until today [--json]
```

### `ai-conversation-search tree`
View conversation tree structure
```bash
ai-conversation-search tree SESSION_ID [--json]

# A unique prefix works too
ai-conversation-search tree 1c538017

# Just what the human said, bodies included
ai-conversation-search tree 1c538017 --json --role user --no-tools --flat --content
```
An ambiguous prefix is reported as an error rather than resolved to one of the matches.

A session id that is not in the index yet is indexed on the spot and retried, so a
conversation that just ended is readable without running `index` first. Claude Code sessions
only — OpenCode (`oc:`) and Codex (`codex:`) ids are not stored in that layout.

`--role`, `--no-tools` and `--flat` narrow the tree; `--content` adds message bodies, which
are omitted by default so a long session does not serialise to hundreds of KB.

### `ai-conversation-search resume-spec`
Show a resume target as a structured spec without starting it
```bash
ai-conversation-search resume-spec SESSION_ID [--json]
```
Present this and wait for user confirmation before resuming. `resume_command`
is `null` for OpenCode/Codex sessions and when the path cannot be expressed
safely in a shell command — treat `null` as "resume manually".

### `ai-conversation-search preview`
Preview the tail of a session without resuming it (read-only)
```bash
ai-conversation-search preview SESSION_ID [--query PHRASE] [--messages N] [--json]
```
Shows the last N messages (default: 30) with a plain `Project:` / `Messages:` /
`Range:` header. `--query` highlights one phrase (count unchanged); `--json`
returns the `tree --json` envelope plus `query` / `matches` / `project_exists` / `project_basename`.

### `ai-conversation-search prune-observer`
Remove claude-mem observer sessions indexed by earlier versions
```bash
ai-conversation-search prune-observer [--dry-run] [--yes]
```
New observer sessions are skipped at index time, so this only needs running once.
Irreversible and can take several minutes — back up `~/.conversation-search/index.db` first.

Run `--dry-run` first to see what would go. The real run asks for confirmation; without a
terminal (scripts, agent shells) it refuses unless you pass `--yes`.

### `ai-conversation-search pick` *(wrapper only)*
Interactive session picker using fzf with live full-text search
```bash
ai-conversation-search pick [QUERY] [--days N] [--repo NAME] [--here] [--source SOURCE]

# Browse recent sessions interactively
ai-conversation-search pick

# Filter to current repository
ai-conversation-search pick --here

# Pick and resume in one step
eval "$(ai-conversation-search pick)"
```
Requires `fzf` (0.28+) and `jq`. Only available via the wrapper script (plugin install or manual wrapper download).

### `ai-conversation-search setup-hooks` *(wrapper only)*
Install a Claude Code Stop hook for automatic background indexing.

**Plugin users do not need this** — the plugin registers the Stop hook itself. Run it only
after a manual wrapper install.

```bash
ai-conversation-search setup-hooks
```

If you ran it before v0.16.0 and have since installed the plugin, remove the
`ai-conversation-search hook` entry from your `settings.json`. `setup-hooks` only ever looks
inside `settings.json`, so it cannot see the plugin's own hook and will not warn you; left
in place, both fire and two indexers run at once.

## Supported Sources

| Source | Data Location | Session Prefix |
|--------|--------------|---------------|
| **Claude Code** | `~/.claude*/projects/{project}/{session}.jsonl` | *(none)* |
| **OpenCode** | `~/.local/share/opencode/opencode.db` (SQLite) | `oc:` |
| **Codex CLI** | `~/.codex/sessions/{year}/{month}/{day}/*.jsonl` | `codex:` |

- OpenCode DB path can be overridden with `OPENCODE_HOME` environment variable
- OpenCode v2 or later is required (the v1 database schema is not supported)
- Claude Code transcripts written by OpenCode's Claude Agent provider (`entrypoint: "opencode"`) are skipped: the OpenCode session is the single indexed copy
- All sources are automatically detected and indexed together
- Results are tagged with source labels: `[CC]` (Claude Code), `[OC]` (OpenCode), `[CX]` (Codex CLI)

## Architecture

```
~/.claude/                     # Default profile
├── projects/                  # Claude Code conversation files (JSONL)
│   └── {project}/
│       └── {session}.jsonl
└── skills/
    └── conversation-search/  # Optional Skill

~/.claude-personal/            # Additional profiles (auto-discovered)
└── projects/
    └── {project}/
        └── {session}.jsonl

~/.local/share/opencode/
└── opencode.db         # OpenCode conversations (SQLite)

~/.codex/sessions/
└── {year}/{month}/{day}/
    └── *.jsonl          # Codex CLI session files

~/.conversation-search/
└── index.db           # Unified search database (all sources)
```

**Key Purpose**: Find session IDs and project paths to resume past conversations across all AI coding tools.

## How It Works

1. **Multi-Source Indexer**: Scans Claude Code (JSONL), OpenCode (SQLite), and Codex CLI (JSONL) conversations
2. **Smart Extraction**: Hybrid approach - full user content + first 500/last 200 chars for assistant
3. **Meta-Conversation Filtering**: Automatically detects and excludes conversations where Claude used the search tool (prevents search results pollution)
4. **Search**: FTS5 full-text search over extracted content with conversation tree traversal
5. **Calendar Date Filtering**: Intuitive date parameters (`--date yesterday`) using SQLite date functions
6. **Background Auto-Indexing**: Automatic background indexing with TTL-based cooldown (never blocks CLI)
7. **Local Timezone Display**: All timestamps converted to your local timezone for readability

## Advanced Usage

### JSON Output for Scripting

All commands support `--json` flag:
```bash
# Export search results
ai-conversation-search search "authentication" --json > auth_convs.json

# Programmatic processing
ai-conversation-search list --days 30 --json | jq '.results[] | .conversation_summary'
```

`search`, `search --group-by-session` and `list` return
`{"results": [...], "truncated": bool}`. `truncated: true` means `--limit` cut the answer
off, so an empty or short list is not proof that nothing matched. `tree`, `context` and
`status` return their own objects.

## Configuration

**Database location:** `~/.conversation-search/index.db`

**No configuration file needed** - all settings via command-line flags and environment variables.

| Environment Variable | Description |
|---------------------|-------------|
| `CONVERSATION_SEARCH_EXTRA_DIRS` | Additional project directories to scan (colon-separated, `~` expansion supported) |
| `CONVERSATION_SEARCH_INDEX_TTL` | Auto-index cooldown in seconds for `search`/`tree`/`list` (default: 300) |
| `CONVERSATION_SEARCH_HOOK_TTL` | Cooldown in seconds for the `hook` subcommand only (default: 60) |
| `CONVERSATION_SEARCH_FULL_INDEX_TTL` | Full index cooldown in seconds (default: 86400) |
| `OPENCODE_HOME` | Override OpenCode data directory |

**Multi-profile support**: All `~/.claude*/projects/` directories are automatically discovered and indexed.

## Performance

- **Smart Extraction**: Instant (no AI calls), deterministic
- **Indexing Speed**: ~1000+ messages/second (no API latency)
- **Storage**: ~1-2KB per message (extracted text + metadata)
- **Search Speed**: SQLite FTS5 is very fast, even with 100K+ messages
- **Cost**: $0 (no AI API calls during indexing)

## Development

### Setup

```bash
git clone https://github.com/yoshi47/ai-conversation-search
cd ai-conversation-search
cargo build
```

### Run Tests

```bash
cargo test
```

### Project Structure

```
ai-conversation-search/
├── src/
│   ├── main.rs                # Entry point
│   ├── cli.rs                 # CLI argument parsing and commands
│   ├── search.rs              # Search functionality + date filtering
│   ├── summarization.rs       # Smart hybrid extraction
│   ├── date_utils.rs          # Calendar date parsing
│   ├── db.rs                  # Database connection
│   ├── schema.rs              # Schema migrations
│   ├── error.rs               # Error types
│   ├── git_utils.rs           # Git repo root detection
│   └── indexer/
│       ├── mod.rs             # Claude Code indexing + meta-filtering
│       ├── codex.rs           # Codex CLI conversation indexing
│       └── opencode.rs        # OpenCode conversation indexing
├── data/
│   └── schema.sql             # Database schema
├── skills/
│   └── conversation-search/
│       ├── SKILL.md           # Claude Code Skill with query classification
│       └── REFERENCE.md       # Complete command reference
├── Cargo.toml
└── README.md
```

## Troubleshooting

**"Database not found" error:**
```bash
ai-conversation-search init
```

**"No conversations found":**
- Verify conversation data exists in at least one source:
  - Claude Code: `~/.claude/projects/` contains JSONL files
  - OpenCode: `~/.local/share/opencode/opencode.db` exists
  - Codex CLI: `~/.codex/sessions/` contains JSONL files
- Use one of the supported AI coding tools to create some conversations first

**Skill not activating:**
- Check Skill location: `ls ~/.claude/skills/conversation-search/SKILL.md`
- Verify YAML frontmatter format
- Restart Claude Code
- Try explicit trigger: "Search my conversations for X"

## Contributing

PRs welcome! This is an experimental tool to improve Claude Code workflow.

### Areas for Contribution

- Vector embeddings for semantic similarity search
- Web UI for conversation tree visualization
- Export conversation branches as markdown
- Conversation analytics (topics, frequency, etc.)
- Additional Claude Code Skills using the search API

## License

MIT

## Acknowledgments

Originally based on [cc-conversation-search](https://github.com/akatz-ai/cc-conversation-search) by akatz-ai (MIT), now an independent project with multi-source support (Claude Code, OpenCode, Codex CLI), hybrid indexing, and a bundled Claude Code plugin.

Built for the AI coding ecosystem. Uses smart hybrid extraction for instant, cost-free indexing.
