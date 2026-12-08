# Messages for agents in herdr panes

If you receive a message beginning with `[herdr-usage]`, follow the steps for that message below. The herdr-usage plugin coordinates work around Claude Code and Codex CLI plan usage resets. You can link this file from your `AGENTS.md` or `CLAUDE.md`.

The plugin sends messages to working panes running the affected agent, plus the pane that just finished its turn. A Claude limit reaches Claude panes; a Codex limit reaches Codex panes. Each usage window triggers a message once, with retries if listing panes or sending a message fails. `{detalle}` describes the usage level, such as `de 5 h al 91 %`, `semanal al 95 %`, or `de 5 h al 92 % y semanal al 90 %`.

## When asked to save and keep working

This is the default threshold message in herdr-usage 0.4.0:

> [herdr-usage] El uso del plan va {detalle}. Guarda tu avance sin detenerte: haz commit y push de tu rama y deja una nota breve de dónde vas y qué sigue. Luego continúa con lo que estabas haciendo; si ya habías terminado, no empieces nada nuevo. Si el uso se acaba antes de que termines, te aviso cuando se reinicie para que retomes.

1. Commit the work on your current branch and push it. If the push fails, keep the local commit and report the failure.
2. Leave a brief note stating where you are and what comes next.
3. Continue the current task. If you had already finished it, start nothing new.

The plugin does not read your note; you or a person can use it if the usage limit interrupts the task.

## When usage resets after that message

The plugin sends this message to the same panes if they retain the same agent session and are `idle` or `done`:

> [herdr-usage] Ya se reinició el uso del plan. Si el límite te cortó a media tarea, retoma donde te quedaste según tu nota; si ya habías terminado, no hace falta hacer nada.

1. If the limit interrupted your task, read your note and resume where you left off.
2. If you had finished the task, do nothing.

## When asked to stop before the cutoff

This message is used when `on_threshold` is set to `stop`:

> [herdr-usage] El uso del plan va {detalle}. Antes del corte, cierra lo que llevas: haz commit y push de tu rama y deja una nota breve de dónde te quedaste y qué sigue. No empieces nada nuevo; cuando se reinicie el uso te aviso para que retomes.

1. Finish the current step, or pause it at a stable point.
2. Commit the work on your current branch, then push it. If the push fails, keep the local commit and report the failure in your response.
3. In that response, leave a short note stating where you stopped, what to do next, and which files or commands matter.
4. Start no new work. Remain idle until you receive a resume or cancellation message.

If you have no work in progress, say so and remain idle. The plugin does not read your note; it is there for you or a person to use when work resumes.

## When usage resets after a stop

The plugin sends this message to the same panes if they retain the same agent session and are `idle` or `done`:

> [herdr-usage] Ya se reinició el uso del plan. Retoma donde te quedaste, según la nota que dejaste antes del corte.

1. Reread the note you left before the cutoff.
2. Check the repository’s current branch and uncommitted changes.
3. Continue with the next step recorded in your note.

## When a stop is canceled

If usage drops at least five points below the threshold before the reset, the plugin cancels the pending notice and resume task. Only panes that received a `stop` message receive this cancellation message:

> [herdr-usage] El aviso anterior quedó cancelado: el uso del plan está por debajo del límite. Puedes seguir trabajando.

1. Read the note you left before stopping.
2. Continue working from where you stopped.

If the plugin cannot list panes during cancellation, it keeps the notice pending and retries on the next event.

## Configuration and other behavior

Since 0.4.0, `on_threshold` controls what happens at the usage threshold for both Claude and Codex. Its default is `checkpoint`; the default `threshold` is 90%. With `notify`, agents receive no messages: herdr only shows a notice at the threshold and another when the window resets.

The plugin reads `config.toml` from the directory herdr provides in `HERDR_PLUGIN_CONFIG_DIR`. On the author’s Linux VPS, that directory is `~/.config/herdr/plugins/config/herdr-usage/`. Outside herdr, it uses `$XDG_CONFIG_HOME/herdr/plugins/config/herdr-usage/`, or `~/.config/herdr/plugins/config/herdr-usage/` when `XDG_CONFIG_HOME` is unset. The file does not exist until you create it; without one, the defaults apply.

The file uses `key = value` lines. Quotes around values are optional, and `#` starts a comment, including at the end of a line. For example:

```toml
# herdr-usage
on_threshold = "stop"
threshold = 95
```

`on_threshold` accepts `checkpoint`, `stop`, or `notify`. `threshold` must be a number greater than 0 and no greater than 100. If any setting is invalid, the plugin logs the error and uses defaults for the entire file; it keeps running. Command-line options override the file: `herdr-usage hook --on-threshold <checkpoint|stop|notify>` and `--threshold <n>`. The reset margin, two minutes by default, remains a command-line-only `--margin` option. `herdr-usage status` reads the same file and reports the active mode.

Codex usage is read from its local session files after Codex writes a response, so a new usage reading may appear only after you finish responding. The plugin tracks Claude and Codex separately, including their usage readings, state, and resume tasks. In the author’s demo of the `stop` behavior, a Claude Haiku agent committed its work, reported that its push failed because the repository had no remote, and continued from its note after receiving the resume message.
