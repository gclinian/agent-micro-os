use wakeframe_kernel::*;

#[derive(Default)]
struct Probe {
    outputs: Vec<(Port, u32)>,
    commits: Vec<(u8, State)>,
    fail: bool,
}
impl Device for Probe {
    fn checkpoint(&mut self, k: u8, s: State) -> Result<(), Fault> {
        if self.fail {
            return Err(Fault::Storage);
        }
        self.commits.push((k, s));
        Ok(())
    }
    fn output(&mut self, p: Port, v: u32) {
        self.outputs.push((p, v));
    }
}

#[test]
fn bounded_fifo_retains_order_and_records_loss() {
    let mut q = Mailbox::<2>::new();
    let e = Topic(3);
    for i in 0..3 {
        q.push(e.event(i));
    }
    assert_eq!(q.pop(), Some(e.event(0)));
    q.push(e.event(3));
    assert_eq!(q.pop(), Some(e.event(1)));
    assert_eq!(q.pop(), Some(e.event(3)));
    assert_eq!(q.pop(), None);
    assert_eq!(q.dropped, 1);
}

const EVENT: Topic = Topic(1);
const REPORT: Port = Port(0);
fn policy(key: u8) -> Policy {
    Policy {
        grant: REPORT,
        fuel: 4,
        storage_key: Some(key),
    }
}
const BASE: Program = Program {
    entries: &[(EVENT, 0)],
    code: &[Op::Input, Op::Store(Slot::A), Op::Emit(REPORT)],
};

#[test]
fn faulty_agent_is_quarantined_before_commit_and_peer_keeps_running() {
    static LOOPS: Program = Program {
        code: &[Op::Jump(0)],
        ..BASE
    };
    static ESCAPES: Program = Program {
        code: &[Op::Store(Slot::A), Op::Emit(Port(1))],
        ..BASE
    };
    static BAD_JUMP: Program = Program {
        code: &[Op::Jump(99)],
        ..BASE
    };
    for (program, expected) in [
        (&LOOPS, Fault::Fuel),
        (&ESCAPES, Fault::Permission),
        (&BAD_JUMP, Fault::BadPc),
    ] {
        let mut device = Probe::default();
        let mut bad = Agent::new(program, policy(1), [1, 0]);
        let mut peer = Agent::new(&BASE, policy(2), [0; 2]);
        assert_eq!(bad.dispatch(EVENT.event(5), &mut device), Err(expected));
        assert_eq!(bad.fault, Some(expected));
        bad.dispatch(EVENT.event(8), &mut device).unwrap();
        peer.dispatch(EVENT.event(7), &mut device).unwrap();
        assert_eq!(device.outputs, [(REPORT, 7)]);
        assert_eq!(device.commits, [(2, [7, 0])]);
    }
}

#[test]
fn failed_checkpoint_prevents_output_and_unchanged_state_skips_flash() {
    let mut device = Probe {
        fail: true,
        ..Probe::default()
    };
    let mut agent = Agent::new(&BASE, policy(1), [0; 2]);
    agent.dispatch(EVENT.event(0), &mut device).unwrap();
    assert_eq!(
        agent.dispatch(EVENT.event(1), &mut device),
        Err(Fault::Storage)
    );
    assert_eq!(device.outputs, [(REPORT, 0)]);
}
