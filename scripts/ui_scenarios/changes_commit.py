"""Asking the agent to commit from the changes panel: idle, at work, once
all is committed, with new commits on the base, and in a worktree without an
agent."""

from ui_git import DEMO, Project, source  # noqa: F401

COUNT = "src/count.rs"


def run(ui):
    p = Project(ui)
    go = ui.state / "go"

    def asked():
        return [text for text in p.received() if text.startswith("Commit what is uncommitted")]

    def work():
        """Has the agent work until `go` is there."""
        go.unlink(missing_ok=True)
        p.send(f"run : count the waits; while [ -d {go.parent} ] && [ ! -e {go} ]; do sleep 0.05; done")
        p.eventually(lambda: p.agent()["status"].startswith("work"), "the agent works")

    with ui.step("an idle agent is asked, and commits nothing"):
        p.commit("add the count", {COUNT: source("count")}, at=p.main)
        p.git("reset", "-q", "--hard", "main")
        p.commit("count what waits", {COUNT: source("count", changed=[1])})
        p.write(COUNT, source("count", changed=[1, 2]))
        p.write("notes.txt", "look at the badge\n")
        p.open()
        ui.reach("changes-commit", 10)
        ui.shot("closed")
        p.press("changes-commit")
        p.eventually(lambda: len(asked()) == 1, "the agent got it")
        p.rest()
        ui.reach("changes-commit", 10)
        p.press("changes-history-toggle")
        ui.reach("changes-commit", 5)
        ui.shot("open")

    with ui.step("one at work has it queued, once"):
        work()
        p.press("changes-commit")
        ui.reach("changes-commit-asked-blocked", 5)
        p.keys("c", "c")
        ui.check(p.agent()["queued"] == 1, "it was asked twice")
        ui.shot("asked")

    with ui.step("all is committed: there is nothing to ask for"):
        p.git("add", "-A")
        p.git("commit", "-qm", "count the rest")
        p.gone("changes-commit")
        p.gone("changes-commit-asked")
        go.touch()
        p.eventually(lambda: len(asked()) == 2, "the agent got it")
        p.rest()
        ui.reach("changes-merge", 10)

    with ui.step("by key, with new commits on the base and the list closed"):
        p.write("notes.txt", "look at it again\n")
        p.commit("log every request", {"log.rs": source("log", 2)}, at=p.main)
        ui.reach("changes-base-has-1", 10)
        ui.reach("changes-commit", 10)
        p.press("changes-history-toggle")
        ui.reach("changes-base-news", 5)
        p.gone("changes-commit")
        p.keys("c")
        p.eventually(lambda: len(asked()) == 3, "the agent got it")
        ui.shot("base-news")
        p.rest()

    with ui.step("without an agent, one is started"):
        p.press("changes-history-toggle")
        ui.chasm_out("none", "beacon", "ctl", "act", "archive", p.session)
        ui.absent(f"session-title-{p.session}", 10)
        p.press("changes-commit")
        p.eventually(lambda: len(asked()) == 4, "a new agent got it", 30)
        ui.reach("changes-commit", 15)
        ui.shot("started")
