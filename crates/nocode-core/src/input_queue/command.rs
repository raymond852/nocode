//! 优先级命令队列（原版 `runtime/command-queue.ts`）。

/// 命令优先级。原版还有一档 `later`，这里用不到：startNow 与 sendQueuedNow 用 `Now`，
/// 普通提交用 `Next`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandPriority {
    Now,
    Next,
}

impl CommandPriority {
    fn rank(self) -> u8 {
        match self {
            Self::Now => 0,
            Self::Next => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCommand<T> {
    pub id: String,
    pub priority: CommandPriority,
    pub payload: T,
}

#[derive(Debug)]
pub struct RuntimeCommandQueue<T> {
    commands: Vec<RuntimeCommand<T>>,
    sequence: u64,
}

impl<T> Default for RuntimeCommandQueue<T> {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            sequence: 0,
        }
    }
}

impl<T> RuntimeCommandQueue<T> {
    /// 入队，返回命令 id。
    pub fn enqueue(&mut self, priority: CommandPriority, payload: T) -> String {
        self.sequence += 1;
        let id = format!("runtime_command_{}", self.sequence);
        self.commands.push(RuntimeCommand {
            id: id.clone(),
            priority,
            payload,
        });
        id
    }

    /// 取优先级最高的一条；同档先进先出。
    pub fn dequeue(&mut self) -> Option<RuntimeCommand<T>> {
        let index = self.select_next_index()?;
        Some(self.commands.remove(index))
    }

    pub fn drain(&mut self) -> Vec<RuntimeCommand<T>> {
        std::mem::take(&mut self.commands)
    }

    pub fn has_pending(&self) -> bool {
        !self.commands.is_empty()
    }

    fn select_next_index(&self) -> Option<usize> {
        let mut best: Option<(usize, u8)> = None;
        for (index, command) in self.commands.iter().enumerate() {
            let rank = command.priority.rank();
            // 严格小于：同档保持入队顺序
            if best.is_none_or(|(_, current)| rank < current) {
                best = Some((index, rank));
            }
        }
        best.map(|(index, _)| index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_payloads(queue: &mut RuntimeCommandQueue<&'static str>) -> Vec<&'static str> {
        std::iter::from_fn(|| queue.dequeue().map(|c| c.payload)).collect()
    }

    #[test]
    fn priorities_win_and_equal_priorities_stay_fifo() {
        let mut queue = RuntimeCommandQueue::default();
        queue.enqueue(CommandPriority::Next, "next-1");
        queue.enqueue(CommandPriority::Now, "now-1");
        queue.enqueue(CommandPriority::Next, "next-2");
        queue.enqueue(CommandPriority::Now, "now-2");
        assert_eq!(
            drain_payloads(&mut queue),
            vec!["now-1", "now-2", "next-1", "next-2"]
        );
        assert!(queue.dequeue().is_none());
    }

    #[test]
    fn ids_are_sequential_and_never_reused() {
        let mut queue = RuntimeCommandQueue::default();
        assert_eq!(
            queue.enqueue(CommandPriority::Next, ()),
            "runtime_command_1"
        );
        queue.dequeue();
        assert_eq!(
            queue.enqueue(CommandPriority::Next, ()),
            "runtime_command_2"
        );
    }
}
