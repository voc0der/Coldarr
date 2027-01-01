use std::io::BufRead as _;

use anyhow::bail;

use super::Session;
use crate::mover::{self, Lock, MoveStatus, RunProgress, RunSnapshot};
use crate::planner::MoveEntry;

impl Session<'_> {
    pub(super) fn apply(&mut self, yes: bool) -> anyhow::Result<()> {
        let engine = self.load_engine()?;

        // Refuse before even building the plan: moves already running inside
        // Radarr/Sonarr or the download client (from a previous apply, even one whose Coldarr
        // process is long gone) mean current disk numbers are mid-move garbage and new
        // moves would overlap in-flight writes.
        if let Some(busy) = engine.moves_in_flight()? {
            bail!("refusing to plan or apply: {busy}");
        }
        engine.check_storage()?;

        let (inventory, plan) = self.plan(&engine)?;
        if plan.entries.is_empty() {
            self.print("\nNothing to do.\n");
            return Ok(());
        }
        if !yes && !self.confirm(plan.entries.len()) {
            self.print("Aborted - no changes made.\n");
            return Ok(());
        }

        let _lock = Lock::acquire(&self.config_dir())?;
        let follow_up = engine.start_follow_up();

        self.print("\nApplying - one move at a time per destination volume, so this can take a while for large plans:\n");
        let progress = mover::run(
            engine.arr_mover(follow_up.as_ref()),
            &plan.entries,
            &inventory.storage.volume_of(),
            engine.move_options(),
        );
        let result = self.follow(&progress);

        let moved = result.moved().count();
        let failed = result.failed().count();
        self.print(format_args!("\nMoved {moved} item(s).\n"));
        if failed > 0 {
            self.print(format_args!("Failed to move {failed} item(s):\n"));
            for entry in result.failed() {
                self.print(format_args!(
                    "  - {}: {}\n",
                    entry.entry.item.title, entry.error
                ));
            }
        }

        if moved > 0
            && let Some(library) = engine.media_library()
        {
            let server = library.server();
            self.print(format_args!(
                "Finishing {}'s refresh of the moved items...\n",
                server.title()
            ));
            if let Err(err) = engine.finish_follow_up(result.moved(), follow_up.as_deref()) {
                self.warn(format_args!("warning: {} update: {err:#}", server.app()));
            }
        }

        if failed > 0 {
            bail!("{failed} move(s) failed");
        }
        Ok(())
    }

    /// Only a plain yes is one.
    fn confirm(&mut self, moves: usize) -> bool {
        self.print(format_args!("\nProceed with {moves} move(s)? [y/N]: "));
        let mut answer = String::new();
        let _ = self.input.read_line(&mut answer);
        matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
    }

    /// Prints a line every time an item's status changes, until the whole run finishes.
    pub(super) fn follow(&mut self, progress: &RunProgress<MoveEntry>) -> RunSnapshot<MoveEntry> {
        let mut seen = RunSnapshot::default();
        while !seen.done {
            let now = progress.wait_for_change(&seen);
            for (i, entry) in now.entries.iter().enumerate() {
                if seen
                    .entries
                    .get(i)
                    .is_some_and(|before| before.status == entry.status)
                {
                    continue;
                }
                let title = &entry.entry.item.title;
                match entry.status {
                    MoveStatus::Pending => {}
                    MoveStatus::Moving => {
                        self.print(format_args!(
                            "  moving:  {title} -> {}\n",
                            entry.entry.to_path
                        ));
                    }
                    MoveStatus::Done => self.print(format_args!("  done:    {title}\n")),
                    MoveStatus::Failed => {
                        self.print(format_args!("  failed:  {title}: {}\n", entry.error));
                    }
                }
            }
            seen = now;
        }
        seen
    }
}
