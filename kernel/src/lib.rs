//! Bounded event dispatch for statically installed device agents.
#![no_std]
#![forbid(unsafe_code)]

pub mod journal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Topic(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub topic: Topic,
    pub value: u32,
}
impl Topic {
    pub const fn event(self, value: u32) -> Event {
        Event { topic: self, value }
    }
}

/// Single producer/consumer operations must be serialized by the board.
pub struct Mailbox<const N: usize> {
    events: [Event; N],
    head: usize,
    len: usize,
    pub dropped: u32,
}

impl<const N: usize> Mailbox<N> {
    pub const fn new() -> Self {
        assert!(N > 0);
        Self {
            events: [Topic(0).event(0); N],
            head: 0,
            len: 0,
            dropped: 0,
        }
    }
    pub fn push(&mut self, event: Event) {
        if self.len == N {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        self.events[(self.head + self.len) % N] = event;
        self.len += 1;
    }
    pub fn pop(&mut self) -> Option<Event> {
        if self.len == 0 {
            return None;
        }
        let event = self.events[self.head];
        self.head = (self.head + 1) % N;
        self.len -= 1;
        Some(event)
    }
}

impl<const N: usize> Default for Mailbox<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// The only two words an agent can load or store.
pub type State = [u32; 2];

#[derive(Clone, Copy)]
pub enum Slot {
    A,
    B,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port(pub u8);

#[derive(Clone, Copy)]
pub enum Op {
    Input,
    Literal(u32),
    Load(Slot),
    Store(Slot),
    Add(u32),
    Jump(u8),
    JumpIfZero(u8),
    Return,
    Emit(Port),
}

/// Statically installed topic subscriptions and their instruction offsets.
pub struct Program {
    pub entries: &'static [(Topic, u8)],
    pub code: &'static [Op],
}

/// Supplied by the installer independently of the program.
#[derive(Clone, Copy)]
pub struct Policy {
    pub grant: Port,
    pub fuel: u8,
    pub storage_key: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Fuel,
    BadPc,
    Permission,
    Storage,
}

pub trait Device {
    /// Acknowledge only after the new state is durable.
    fn checkpoint(&mut self, key: u8, state: State) -> Result<(), Fault>;
    fn output(&mut self, port: Port, value: u32);
}

pub struct Agent {
    program: &'static Program,
    policy: Policy,
    state: State,
    pub fault: Option<Fault>,
}

impl Agent {
    pub const fn new(program: &'static Program, policy: Policy, state: State) -> Self {
        Self {
            program,
            policy,
            state,
            fault: None,
        }
    }

    /// Faults quarantine this agent. Other agents in the dispatch round can still run.
    pub fn dispatch(&mut self, event: Event, device: &mut impl Device) -> Result<(), Fault> {
        let Some(&(_, entry)) = self
            .program
            .entries
            .iter()
            .find(|(topic, _)| *topic == event.topic)
        else {
            return Ok(());
        };
        if self.fault.is_some() {
            return Ok(());
        }
        let result = self.step(entry, event.value, device);
        if let Err(fault) = result {
            self.fault = Some(fault);
        }
        result
    }

    fn step(&mut self, entry: u8, input: u32, device: &mut impl Device) -> Result<(), Fault> {
        let mut pc = usize::from(entry);
        let mut state = self.state;
        let mut acc = 0u32;
        for _ in 0..self.policy.fuel {
            let op = *self.program.code.get(pc).ok_or(Fault::BadPc)?;
            pc += 1;
            match op {
                Op::Input => acc = input,
                Op::Literal(value) => acc = value,
                Op::Load(slot) => acc = state[slot as usize],
                Op::Store(slot) => state[slot as usize] = acc,
                Op::Add(value) => acc = acc.wrapping_add(value),
                Op::Jump(to) => pc = usize::from(to),
                Op::JumpIfZero(to) if acc == 0 => pc = usize::from(to),
                Op::JumpIfZero(_) => {}
                Op::Return | Op::Emit(_) => {
                    if let Op::Emit(port) = op
                        && port != self.policy.grant
                    {
                        return Err(Fault::Permission);
                    }
                    if let Some(key) = self.policy.storage_key
                        && self.state != state
                    {
                        device.checkpoint(key, state)?;
                    }
                    self.state = state;
                    if let Op::Emit(port) = op {
                        device.output(port, acc);
                    }
                    return Ok(());
                }
            }
        }
        Err(Fault::Fuel)
    }
}
