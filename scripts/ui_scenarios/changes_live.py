"""An agent that edits and commits while its changes are being read, and a
commit referred to in the chat."""

import json

from ui_git import DEMO, Project, source  # noqa: F401


def band(image, bounds, top, bottom):
    """The pixels of the diff's text, without its line numbers, between two
    heights."""
    left, right = bounds.x + 90, bounds.x + bounds.width - 20
    s = image.scale
    rows = range(round(top * s), round(bottom * s))
    return b"".join(
        image.data[(y * image.width + round(left * s)) * 3:
                   (y * image.width + round(right * s)) * 3] for y in rows)


def run(ui):
    p = Project(ui)
    sync = "crates/sync/src"

    with ui.step("an agent with uncommitted changes"):
        p.commit("add the sync crate", {
            f"{sync}/{name}.rs": source(name, 20) for name in ("backoff", "client", "count")
        }, at=p.main)
        p.git("reset", "-q", "--hard", "main")
        p.commit("fix the first wait", {f"{sync}/backoff.rs": source("backoff", 20, [0])})
        p.write(f"{sync}/client.rs", source("client", 20, range(2, 20)))
        p.write(f"{sync}/count.rs", source("count", 20, range(1, 20, 3)))
        p.open()
        p.shows("all", 3)
        p.keys("u")
        p.shows("uncommitted", 2)

    with ui.step("scrolled into the diff"):
        panel = ui.reach("changes-summary", 5)
        diff = panel._replace(width=1360 - panel.x, height=0)
        middle = panel.x + 200
        ui.demo("scroll", middle, 650, "--", 0, -900)
        p.away()
        before = ui.shot("reading", until=lambda image: True)

    def held(image):
        return band(image, diff, 420, 800) == band(before, diff, 420, 800)

    with ui.step("the agent edits above it: the line read holds"):
        # The turn waits for the scenario at each step.
        go = [ui.state / f"go-{i}" for i in range(3)]
        wait = " ; ".join

        def until(i):
            return f"while [ -d {go[i].parent} ] && [ ! -e {go[i]} ]; do sleep 0.05; done"

        p.send("run : count the waits; " + wait([
            until(0), f"sed -i '3i // Waits are counted.\\n// All of them.' {sync}/client.rs",
            f"echo '// new' > {sync}/a_new_file.rs",
            until(1), "git add -A && git commit -qm 'count the waits'",
            until(2), "echo done >> notes.txt"]))
        p.eventually(lambda: p.agent()["status"].startswith("work"), "the agent works")
        go[0].touch()
        p.shows("uncommitted", 3)
        ui.shot("edited-above", until=held)

    with ui.step("it commits: the commit takes the place of what was uncommitted"):
        go[1].touch()
        p.eventually(lambda: p.log() == ["count the waits", "fix the first wait"], "it committed")
        p.shows("commit-0", 3)
        ui.shot("committed", until=held)

    with ui.step("new changes don't move the commit read"):
        go[2].touch()
        p.rest()
        p.eventually(lambda: p.status() == ["?? notes.txt"], "it wrote notes")
        ui.reach("changes-shows-commit-0", 5)
        ui.shot("still-reading", until=held)

    with ui.step("refer to a commit and to a range in the chat"):
        prompts = len(p.received())
        p.press("changes-history-toggle")
        x, y = p.middle("history-commit-1")
        ui.demo("click", x, y, "cmd")
        ui.shot("chip")
        ui.demo("keys", *"why", "enter")
        p.eventually(lambda: len(p.received()) > prompts, "the agent got it")
        text = p.received()[-1]
        named = json.dumps(dict(hash=p.head(of="HEAD~1"), subject="fix the first wait"),
                           separators=(",", ":"))
        ui.check(text == f"@commit:{named} why", f"the agent got {json.dumps(text)}")
        p.rest()
        ui.shot("sent")

    with ui.step("the same of a range, by key"):
        p.press("history-commit-0")
        p.keys("shift-down", "a")
        ui.demo("keys", "ctrl-f", "d")
        ui.absent("changes-shows-commits-0-to-1", 5)
        ui.demo("keys", "enter")
        p.eventually(lambda: len(p.received()) > prompts + 1, "the agent got it")
        text = p.received()[-1]
        ui.check(text.startswith('@commits:{"count":2,"oldest":{"hash":"' + p.head(of="HEAD~1"))
                 and p.head() in text, f"the agent got {json.dumps(text)}")
