use wakeframe_alarm_panel::*;
use wakeframe_kernel::*;

#[derive(Default)]
struct Panel {
    saved: State,
    commits: usize,
    output: Vec<(Port, u32)>,
}
impl Device for Panel {
    fn checkpoint(&mut self, key: u8, s: State) -> Result<(), Fault> {
        assert_eq!(key, ALARM_KEY);
        self.saved = s;
        self.commits += 1;
        Ok(())
    }
    fn output(&mut self, p: Port, v: u32) {
        self.output.push((p, v));
    }
}
#[test]
fn contact_release_keeps_latch_and_reboot_replays_pin() {
    let mut panel = Panel::default();
    let [mut alarm, _] = install(panel.saved);
    for event in [
        BOOT.event(0),
        CONTACT.event(1),
        CONTACT.event(0),
        HEARTBEAT.event(0),
    ] {
        alarm.dispatch(event, &mut panel).unwrap();
    }
    assert_eq!(panel.output, [(INDICATOR, 0), (INDICATOR, 1)]);
    let [mut alarm, _] = install(panel.saved);
    alarm.dispatch(BOOT.event(0), &mut panel).unwrap();
    assert_eq!(panel.commits, 1);
    alarm.dispatch(RESET.event(0), &mut panel).unwrap();
    assert_eq!(panel.saved, [0; 2]);
    assert_eq!(panel.commits, 2);
}
