//! `/climb`: hands the agent an optimization run with `nanoclimb`.
//!
//! `nanoclimb` is a separate program that runs `nanocode exec` workers against one number. The
//! command does not start it. It sends the agent a prompt with the steps, so the agent finds the
//! files to keep and the scoring command in this workspace, asks for what it cannot know, and
//! starts the run under a budget.

use nanocode_tui::transcript::NoticeLevel;

use crate::app::App;

const USAGE: &str =
    "usage: /climb <goal>, for example /climb make the recoil solver faster, budget $20";

const STEPS: &str = "\
Use the `nanoclimb` command for this. It runs nanocode workers in a loop against one number and \
keeps the best result.

1. Check that `nanoclimb` is on PATH (`nanoclimb --help`). If it is not, say so and stop.
2. Find the three things a run needs, from the goal and this workspace:
   - the file or files the workers may change (`--keep`, one for each file),
   - a command that exits 0 and prints the number (`--eval`). It can print `SCORE: <number>`, \
`NANOCLIMB_SCORE=<number>` or the number alone on the last line,
   - the direction: `--min` or `--max`.
   If the workspace has no such command, write a small one that measures the real thing, run it \
twice to see that the number is stable, and show it to me before you go on.
3. Ask me for a budget in USD if the goal does not give one. Do not choose one for me.
4. Run `nanoclimb init --keep <file> --eval \"<command>\" --min|--max \"<goal>\"`, then \
`nanoclimb eval` to confirm the baseline.
5. Run `nanoclimb run --budget-usd <budget>`. Never run it without `--budget-usd`, and never \
raise the budget. Add `--workers <n>` only if I asked for parallel workers.
6. The run takes a long time. Report the baseline first, then check `nanoclimb status` now and \
then.
7. When it ends, report the baseline, the best number and the cost. The best version of the kept \
files is then in the working tree: review the diff and run the tests before you call it done.";

/// The prompt that `/climb <goal>` sends.
pub(crate) fn prompt(goal: &str) -> String {
    format!("Run an optimization with nanoclimb. Goal: {goal}\n\n{STEPS}")
}

impl App {
    pub(crate) fn climb(&mut self, goal: &str) {
        let goal = goal.trim();
        if goal.is_empty() {
            self.notice(NoticeLevel::Info, USAGE);
            return;
        }
        self.deliver_to_main(prompt(goal));
    }
}

#[cfg(test)]
mod tests {
    use super::prompt;

    #[test]
    fn the_prompt_carries_the_goal_and_the_budget_rule() {
        let text = prompt("make the solver faster, budget $20");
        assert!(text.starts_with(
            "Run an optimization with nanoclimb. Goal: make the solver faster, budget $20\n"
        ));
        assert!(text.contains("Never run it without `--budget-usd`"));
        assert!(text.contains("nanoclimb init --keep"));
    }
}
