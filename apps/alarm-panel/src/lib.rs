//! Installation manifest and agent programs for a latching contact alarm.
#![no_std]
#![forbid(unsafe_code)]

use wakeframe_kernel::{Agent, Op, Policy, Port, Program, Slot, State, Topic};

pub const BOOT: Topic = Topic(0);
pub const CONTACT: Topic = Topic(1);
pub const RESET: Topic = Topic(2);
pub const HEARTBEAT: Topic = Topic(3);
pub const INDICATOR: Port = Port(0);
pub const TELEMETRY: Port = Port(1);
pub const ALARM_KEY: u8 = 1;

// Restore the pin on boot. An asserted contact latches it until an explicit reset.
pub static ALARM: Program = Program {
    entries: &[(BOOT, 0), (CONTACT, 2), (RESET, 6)],
    code: &[
        Op::Load(Slot::A),
        Op::Emit(INDICATOR),
        Op::Input,
        Op::JumpIfZero(9),
        Op::Literal(1),
        Op::Jump(7),
        Op::Literal(0),
        Op::Store(Slot::A),
        Op::Emit(INDICATOR),
        Op::Return,
    ],
};

pub static HEALTH: Program = Program {
    entries: &[(HEARTBEAT, 0)],
    code: &[
        Op::Load(Slot::A),
        Op::Add(1),
        Op::Store(Slot::A),
        Op::Emit(TELEMETRY),
    ],
};

pub fn install(saved: State) -> [Agent; 2] {
    let alarm = Policy {
        grant: INDICATOR,
        fuel: 6,
        storage_key: Some(ALARM_KEY),
    };
    let health = Policy {
        grant: TELEMETRY,
        fuel: 4,
        storage_key: None,
    };
    [
        Agent::new(&ALARM, alarm, saved),
        Agent::new(&HEALTH, health, [0; 2]),
    ]
}
