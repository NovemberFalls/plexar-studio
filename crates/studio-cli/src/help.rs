//! GENERATED from `python web/studio_cli.py <cmd> -h` (COLUMNS=80). Do not edit by hand.

pub const MAIN: &str = r####"usage: plexar-studio [-h] [--machine PEER]
                     {whoami,list,peers,relay,spawn,prompt,send,run,wait,wait-output,read,keys,close,clear,adopt,self-refresh,approval,events,roster}
                     ...

plexar-studio workers CLI -- the agent-facing front of /api/agent/*
(agent_api.py).

positional arguments:
  {whoami,list,peers,relay,spawn,prompt,send,run,wait,wait-output,read,keys,close,clear,adopt,self-refresh,approval,events,roster}
    send                type a line into a worker and submit it (as prompt)
    list                your live workers
    peers               every other live session (read-only; adopt to control)
    relay               send a one-shot message to any live peer session
    clear               reset a worker's conversation, confirmed
    adopt               ask the user to make a peer one of your workers
    self-refresh        clear YOURSELF and restart on a boot line
    approval            status of an adopt / self-refresh request
    events              worker idle / asking / ended / gone events
    roster              bring a named set of workers up from a file

options:
  -h, --help            show this help message and exit
  --machine PEER        run spawn|list|read|send|close on a paired peer Studio
                        (an id from /api/peers), through this Studio's relay
"####;

pub const SUBCOMMANDS: &[(&str, &str)] = &[
    ("whoami", r####"usage: plexar-studio whoami [-h]

options:
  -h, --help  show this help message and exit
"####),
    ("list", r####"usage: plexar-studio list [-h]

options:
  -h, --help  show this help message and exit
"####),
    ("peers", r####"usage: plexar-studio peers [-h]

options:
  -h, --help  show this help message and exit
"####),
    ("relay", r####"usage: plexar-studio relay [-h] [--prefix PREFIX] [--timeout-ms TIMEOUT_MS]
                           peer text

positional arguments:
  peer                  session id or unique name from `peers`
  text                  '-' reads from stdin

options:
  -h, --help            show this help message and exit
  --prefix PREFIX       header line above text ("" omits default sender tag)
  --timeout-ms TIMEOUT_MS
"####),
    ("spawn", r####"usage: plexar-studio spawn [-h] [--name NAME] [--harness HARNESS]
                           [--model MODEL] [--effort EFFORT] [--cwd CWD]
                           [--worktree WORKTREE] [--orch-run ORCH_RUN]
                           [--orch-node ORCH_NODE]
                           [--brief-sha256 BRIEF_SHA256] [--prompt PROMPT]

options:
  -h, --help            show this help message and exit
  --name NAME
  --harness HARNESS     claude-code | codex | antigravity | plexar (plexar-harness) | shell
  --model MODEL
  --effort EFFORT
  --cwd CWD
  --worktree WORKTREE   branch for a fresh git worktree (created if missing)
  --orch-run ORCH_RUN   plexar orch run id to stamp on the worker pane
  --orch-node ORCH_NODE
                        plexar orch node id
  --brief-sha256 BRIEF_SHA256
                        sha256 of the card the worker was handed
  --prompt PROMPT       initial prompt; '-' reads it from stdin
"####),
    ("prompt", r####"usage: plexar-studio prompt [-h] worker text

positional arguments:
  worker
  text        '-' reads from stdin

options:
  -h, --help  show this help message and exit
"####),
    ("run", r####"usage: plexar-studio run [-h] worker command

positional arguments:
  worker
  command

options:
  -h, --help  show this help message and exit
"####),
    ("wait", r####"usage: plexar-studio wait [-h] [--until {settled,idle,waiting}]
                          [--timeout-ms TIMEOUT_MS]
                          worker

positional arguments:
  worker

options:
  -h, --help            show this help message and exit
  --until {settled,idle,waiting}
  --timeout-ms TIMEOUT_MS
"####),
    ("wait-output", r####"usage: plexar-studio wait-output [-h] (--match MATCH | --regex REGEX)
                                 [--after AFTER] [--timeout-ms TIMEOUT_MS]
                                 worker

positional arguments:
  worker

options:
  -h, --help            show this help message and exit
  --match MATCH
  --regex REGEX
  --after AFTER
  --timeout-ms TIMEOUT_MS
"####),
    ("send", r####"usage: plexar-studio send [-h] worker text

positional arguments:
  worker
  text        '-' reads from stdin

options:
  -h, --help  show this help message and exit
"####),
    ("read", r####"usage: plexar-studio read [-h] [--lines LINES] [--ansi] worker

positional arguments:
  worker

options:
  -h, --help     show this help message and exit
  --lines LINES
  --ansi
"####),
    ("keys", r####"usage: plexar-studio keys [-h] worker keys [keys ...]

positional arguments:
  worker
  keys        esc, ctrl+c, enter, up, down, tab, y, n, ...

options:
  -h, --help  show this help message and exit
"####),
    ("close", r####"usage: plexar-studio close [-h] worker

positional arguments:
  worker

options:
  -h, --help  show this help message and exit
"####),
    ("clear", r####"usage: plexar-studio clear [-h] [--then-prompt THEN_PROMPT] worker

positional arguments:
  worker

options:
  -h, --help            show this help message and exit
  --then-prompt THEN_PROMPT
                        boot line to submit after; '-' reads stdin
"####),
    ("adopt", r####"usage: plexar-studio adopt [-h] [--wait-s WAIT_S] peer

positional arguments:
  peer             session id or name from `peers`

options:
  -h, --help       show this help message and exit
  --wait-s WAIT_S  0 returns at once (pending)
"####),
    ("self-refresh", r####"usage: plexar-studio self-refresh [-h] --prompt PROMPT

options:
  -h, --help       show this help message and exit
  --prompt PROMPT  '-' reads stdin
"####),
    ("approval", r####"usage: plexar-studio approval [-h] [--wait-s WAIT_S] id

positional arguments:
  id

options:
  -h, --help       show this help message and exit
  --wait-s WAIT_S
"####),
    ("events", r####"usage: plexar-studio events [-h] [--after AFTER] [--timeout-ms TIMEOUT_MS]
                            [--follow]

options:
  -h, --help            show this help message and exit
  --after AFTER
  --timeout-ms TIMEOUT_MS
  --follow              never return: one JSON line per event (run it under
                        Monitor)
"####),
    ("roster", r####"usage: plexar-studio roster [-h] --file FILE [--only ONLY] [--adopt]
                            [--dry-run]
                            {up,status}

positional arguments:
  {up,status}

options:
  -h, --help   show this help message and exit
  --file FILE
  --only ONLY  comma-separated ids or names
  --adopt      request adoption of rows already live in another session
  --dry-run
"####),
];
