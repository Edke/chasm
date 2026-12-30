"""Merges into one branch, from their queue to their landing: what the
workers' rows, the target's line and the hover cards say at each stage. The
clock runs, as the rows count seconds and the landed count goes by itself."""

import json
import subprocess
import time

# Its fake agents work until interrupted and ask when told to.
DEMO = ["--scenario", "lab"]

# Each merge waits for `go-<branch>` beside the repository, prints it and
# fails unless it is empty.
HOOK = """worktree:
  hooks:
    pre_merge:
      - scripts/check
"""
CHECK = """#!/usr/bin/env bash
echo "check: running tests for $CHASM_BRANCH"
go="$CHASM_PROJECT_ROOT/../go-$CHASM_BRANCH"
while [[ -d "$CHASM_PROJECT_ROOT/.." && ! -e $go ]]; do sleep 0.05; done
said=$(cat "$go"); rm "$go"
[[ -z $said ]] && exit 0
echo "$said"; exit 1
"""
FAILURE = """test keyboard::reaches_every_answer ... FAILED
error: test run failed
check: 1 of 19 checks failed"""


def run(ui):
    repo = ui.state / "acme"

    def git(path, *args):
        subprocess.run(["git", "-C", path, "-c", "user.name=demo",
                        "-c", "user.email=demo@example.invalid", *args],
                       check=True, capture_output=True, timeout=10)

    def commit(path, name, text, message):
        file = path / name
        file.parent.mkdir(exist_ok=True)
        file.write_text(text)
        if text.startswith("#!"):
            file.chmod(0o755)
        git(path, "add", name)
        git(path, "commit", "-q", "-m", message)

    def go(branch, said=""):
        tmp = ui.state / "go.tmp"
        tmp.write_text(said)
        tmp.rename(ui.state / f"go-{branch}")

    def wait(target):
        return ui.reach(target, 15)

    def agents():
        out = ui.chasm_out("none", "acme", "agent", "list", "--json")
        return [json.loads(line) for line in out.splitlines()]

    def away():
        ui.demo("move", 900, 700)

    def card(target, branch, shot):
        """Rests on `target` until the card of `branch` shows, and shoots it."""
        at = wait(target)
        away()
        ui.demo("move", at.x + at.width / 2, at.y + at.height / 2)
        wait(f"merge-card-{branch}")
        ui.shot(shot)
        away()

    with ui.step("a lead with four workers"):
        commit(repo, ".chasm.yaml", HOOK, "check before merging")
        commit(repo, "scripts/check", CHECK, "add the check")

        def start(by, branch, *prompt):
            known = {a["session"] for a in agents()}
            ui.chasm_out(by, "acme", "agent", "new", "--branch", branch, *prompt)
            return next(a["session"] for a in agents() if a["session"] not in known)

        # Workers list under a lead only in a worktree of its own.
        lead = start("none", "polish", "--wait", "done planning the polish round")
        names = {"keyboard-answers": "work on reaching every answer by keyboard",
                 "menu-shortcuts": "work on shortcuts in the session menu",
                 "link-diffs": "work on opening diffs from links",
                 "usage-tooltip": "work on naming the account in the usage tooltip",
                 "typo-fix": "work on the typo in the readme"}
        # The last is nobody's worker: its worktree keeps its own heading.
        workers = {name: start("none" if name == "typo-fix" else lead, name, prompt)
                   for name, prompt in names.items()}
        paths = {name: ui.chasm_out("none", "acme", "worktree", "path", name).strip()
                 for name in names}
        for name in names:
            path = type(repo)(paths[name])
            commit(path, f"src/{name}.ts", "export {}\n", f"add {name}")
        # What it changes, another lands first.
        commit(type(repo)(paths["link-diffs"]), "README.md", "# acme, linked\n", "link it")
        commit(type(repo)(paths["usage-tooltip"]), "README.md", "# acme, metered\n", "meter it")
        at = wait(f"worktree-agent-{lead}")
        ui.demo("click", at.x + at.width / 2, at.y + at.height / 2)

    def merge(name):
        # From outside its worktree: chasm would take a command there that
        # no agent of its runs for the user's, and keep the worktree.
        return ui.chasm(workers[name], "acme", "worktree", "merge", name)

    def ended(proc, ok):
        out, _ = proc.communicate(timeout=30)
        ui.check((proc.returncode == 0) == ok, f"merge exited {proc.returncode}")
        return out.decode()

    with ui.step("three merges, one at a time"):
        first = merge("keyboard-answers")
        wait("merge-checks-keyboard-answers")
        second = merge("menu-shortcuts")
        wait("merge-queued1-menu-shortcuts")
        third = merge("link-diffs")
        card("merge-queued2-link-diffs", "link-diffs", "queued")
        card("merge-checks-keyboard-answers", "keyboard-answers", "checks")

    with ui.step("a failed check, first while its agent works on it"):
        go("keyboard-answers", FAILURE)
        ended(first, False)
        wait("merge-checks-menu-shortcuts")
        wait("merge-queued1-link-diffs")
        card("merge-failed-keyboard-answers", "keyboard-answers", "failed")

    with ui.step("then once it stopped"):
        ui.chasm_out("none", "acme", "agent", "interrupt", workers["keyboard-answers"])
        card("merge-stopped-keyboard-answers", "keyboard-answers", "not-merged")

    with ui.step("its next try queues"):
        ui.chasm_out("none", "acme", "agent", "send", workers["keyboard-answers"],
                     "work on the failing test")
        # What it works on now, chasm can't tell.
        time.sleep(1)
        wait("merge-stopped-keyboard-answers")
        first = merge("keyboard-answers")
        card("merge-queued2-keyboard-answers", "keyboard-answers", "retry-queued")

    with ui.step("the first lands and its worktree goes"):
        go("menu-shortcuts")
        ended(second, True)
        wait("landed-1-acme")
        wait("merge-checks-link-diffs")
        ui.shot("landed-one")
        go("link-diffs")
        ended(third, True)
        wait("landed-2-acme")
        card("merge-checks-keyboard-answers", "keyboard-answers", "second-try")

    with ui.step("a conflict, and then its agent asks"):
        fourth = merge("usage-tooltip")
        wait("merge-queued1-usage-tooltip")
        go("keyboard-answers")
        ended(first, True)
        wait("landed-3-acme")
        ui.check("conflict" in ended(fourth, False), "not a conflict")
        card("merge-failed-usage-tooltip", "usage-tooltip", "conflict")
        ui.chasm_out("none", "acme", "agent", "send", workers["usage-tooltip"],
                     "--interrupt", "question")
        # The question takes the place of why its merge failed.
        ui.absent("merge-failed-usage-tooltip", 10)
        ui.absent("merge-stopped-usage-tooltip")
        ui.shot("question")

    with ui.step("a worktree with its own heading"):
        fifth = merge("typo-fix")
        card("merge-checks-typo-fix", "typo-fix", "heading")
        go("typo-fix")
        ended(fifth, True)
        wait("landed-4-acme")
        landed = time.monotonic()

    with ui.step("the count goes by itself"):
        ui.wait_id("landed-4-acme")
        time.sleep(max(0, landed + 28 - time.monotonic()))
        ui.wait_id("landed-4-acme")
        time.sleep(4)
        ui.absent("landed-4-acme")
        ui.shot("quiet")

