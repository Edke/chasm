"""Rebasing from the changes panel: clean under uncommitted changes and
undone, stopped and aborted, resolved by hand, finished by the agent, and
with changes set aside that conflict with what came."""

from ui_git import DEMO, Project, source  # noqa: F401

COUNT = "crates/sync/src/count.rs"
CLIENT = "crates/sync/src/client.rs"
DOCS = "docs/count.md"
MARKERS = ("<" * 7, "=" * 7, ">" * 7)


def run(ui):
    p = Project(ui)

    def mark(text, line, new):
        """`text` with one line of it replaced."""
        lines = text.splitlines(keepends=True)
        lines[line - 1] = new + "\n"
        return "".join(lines)

    base = {COUNT: source("count", 12), CLIENT: source("client", 12)}

    def same(head, tree, status, what):
        p.eventually(lambda: (p.head(), p.tree(), p.status()) == (head, tree, status), what)

    with ui.step("a branch behind its base, with uncommitted changes"):
        p.commit("add the sync crate", base, at=p.main)
        p.git("reset", "-q", "--hard", "main")
        p.commit("count what waits", {COUNT: mark(base[COUNT], 60, "// counted")})
        p.commit("explain the count", {"docs/count.md": "# Count\n"})
        p.commit("log every request", {"log.rs": source("log", 2)}, at=p.main)
        p.write(CLIENT, mark(base[CLIENT], 10, "// not committed"))
        p.git("add", CLIENT)
        p.write("notes.txt", "look at the badge\n")
        head, tree, status = p.head(), p.tree(), p.status()

    with ui.step("a clean rebase, and its undo"):
        p.open()
        p.shows("all", 4)
        p.press("changes-history-toggle")
        p.rebase(1)
        p.eventually(lambda: p.git("merge-base", "HEAD", "main") == p.head(p.main), "it is rebased")
        ui.reach("toast-action", 10)
        ui.check(p.log() == ["explain the count", "count what waits"], "the commits changed")
        after = dict(tree) | {"log.rs": source("log", 2).encode()}
        p.eventually(lambda: p.tree() == after and p.status() == status,
                     "the uncommitted changes are back")
        p.shows("all", 4)
        ui.shot("rebased")
        p.press("toast-action")
        same(head, tree, status, "everything is as before the rebase")
        ui.shot("undone")

    with ui.step("a rebase that stops"):
        p.commit("count by the thousand", {COUNT: mark(base[COUNT], 60, "// by the thousand")},
                 at=p.main)
        # So that both commits of the branch conflict.
        p.commit("bump the timeout",
                 {"time.rs": source("time", 2), "docs/count.md": "# Thousands\n"}, at=p.main)
        p.rebase(3)
        ui.reach("changes-rebase-ask", 15)
        ui.check(p.status() == [f"UU {COUNT}"], "expected one conflict, the rest set aside")
        p.shows("stopped", 1)
        ui.shot("stopped")

    with ui.step("aborted, all is as before"):
        p.press("changes-rebase-abort")
        same(head, tree, status, "everything is as before the rebase")
        ui.check(p.git("symbolic-ref", "--short", "HEAD") == p.branch, "not on the branch")
        p.shows("all", 4)

    def finished():
        """The rebase is done, with both sides kept and what was set aside
        back."""
        p.eventually(lambda: p.git("symbolic-ref", "-q", "--short", "HEAD", ok=False) == p.branch
                     and p.status() == status, "the rebase is done")
        ui.check(p.log() == ["explain the count", "count what waits"], "the commits changed")
        ui.check(p.git("merge-base", "HEAD", "main") == p.head(p.main), "it isn't on main")
        now = p.tree()
        ui.check(now["notes.txt"] == tree["notes.txt"] and now[CLIENT] == tree[CLIENT],
                 "the uncommitted changes aren't back")
        ui.check(b"// counted" in now[COUNT] and b"// by the thousand" in now[COUNT]
                 and now[DOCS] == b"# Thousands\n# Count\n", "a side is missing")
        ui.absent("changes-rebase-stopped", 10)

    with ui.step("resolved by hand, commit by commit, and undone"):
        p.rebase(3)
        ui.reach("changes-rebase-ask", 15)
        for file in (COUNT, DOCS):
            p.eventually(lambda: p.status() == [f"{'UU' if file == COUNT else 'AA'} {file}"],
                         f"it stopped at {file}")
            lines = p.tree()[file].decode().splitlines(keepends=True)
            p.write(file, "".join(x for x in lines if x[:7] not in MARKERS))
            ui.reach("changes-rebase-continue", 15)
            ui.shot("resolved" if file == COUNT else "resolved-again")
            p.press("changes-rebase-continue")
        finished()
        ui.reach("toast-action", 5)
        ui.shot("went-on")
        p.press("toast-action")
        same(head, tree, status, "everything is as before the rebase")

    with ui.step("the agent is asked, and finishes it"):
        p.rebase(3)
        ui.reach("changes-rebase-ask", 15)
        prompts = len(p.received())
        p.press("changes-rebase-ask")
        p.eventually(lambda: len(p.received()) > prompts, "the agent is asked")
        asked = p.received()[-1]
        ui.check(COUNT in asked and "count what waits" in asked,
                 "the agent wasn't told of the conflict")
        p.rest()
        go, done = ui.state / "go", ui.state / "resolved"
        go_on = "chasm worktree rebase --continue"
        p.send(f"run : resolve it; sed -i -e '/^[<=>]\\{{7\\}}/d' {COUNT}; {go_on}; "
               f"while [ -d {go.parent} ] && [ ! -e {go} ]; do sleep 0.05; done; "
               f"sed -i -e '/^[<=>]\\{{7\\}}/d' {DOCS}; {go_on}; touch {done}")
        p.eventually(lambda: p.status() == [f"AA {DOCS}"], "the agent came to the second conflict")
        # Neither asked again nor continued beside it.
        ui.reach("changes-rebase-abort-blocked", 10)
        p.gone("changes-rebase-ask")
        p.gone("changes-rebase-continue")
        ui.shot("agent-at-it")
        go.touch()
        finished()
        p.eventually(done.exists, "the agent is done")
        p.rest()
        ui.shot("agent-finished")

    with ui.step("changes set aside that conflict: undo the rebase"):
        head, tree, status = p.head(), p.tree(), p.status()
        p.commit("name the client", {CLIENT: mark(base[CLIENT], 10, "// from main")}, at=p.main)
        p.rebase(1)
        ui.reach("changes-aside-undo", 15)
        ui.check(p.status() == [] and p.log()[0] == "explain the count", "it isn't clean")
        ui.shot("set-aside")
        p.press("changes-aside-undo")
        same(head, tree, status, "everything is as before the rebase")
        ui.absent("changes-aside", 10)

    with ui.step("or put them back with conflict markers"):
        p.rebase(1)
        ui.reach("changes-aside-back", 15)
        p.press("changes-aside-back")
        p.eventually(lambda: b"<<<<<<<" in p.tree()[CLIENT], "they are back with markers")
        ui.check(b"// from main" in p.tree()[CLIENT] and b"// not committed" in p.tree()[CLIENT],
                 "a side is missing")
        ui.check(p.tree()["notes.txt"] == b"look at the badge\n", "the notes aren't back")
        ui.absent("changes-aside", 10)
        p.press("history-uncommitted")
        p.shows("uncommitted", 2)
        ui.shot("markers")
