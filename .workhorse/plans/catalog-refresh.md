# Manual model catalogue refresh

Add a forced catalogue refresh operation to the running service.
The operation fetches enabled sources even when their cache is fresh, reports each source's outcome without credential values or response bodies, and retains usable old catalogue entries when a fetch fails.
It publishes successful sources through the same atomic catalogue replacement as the background cycle.

Expose the operation through `toker catalog refresh` and the routing page's models tab.
The command prints the source results, and the TUI shows a concise outcome then reloads its snapshot.
Neither path writes catalogue files directly; the running service owns them.

After the refresh path works, inspect the presentation form and catalogue offers to design a shorter way to publish Codex subscription models in Claude's picker.
