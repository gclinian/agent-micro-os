//! Replay dispatched events from the board's UART log on a host.
use std::io::{self, BufRead};
use wakeframe_alarm_panel::{INDICATOR, TELEMETRY, install};
use wakeframe_kernel::{Device, Fault, Port, State, Topic};

struct Console;

impl Device for Console {
    fn checkpoint(&mut self, _: u8, _: State) -> Result<(), Fault> {
        Ok(())
    }
    fn output(&mut self, port: Port, value: u32) {
        match port {
            INDICATOR => println!("alarm={value}"),
            TELEMETRY => println!("health={value}"),
            _ => unreachable!(),
        }
    }
}

fn pair(text: &str) -> Result<State, Box<dyn std::error::Error>> {
    let (a, b) = text.split_once(',').ok_or("expected a pair of integers")?;
    Ok([a.parse()?, b.parse()?])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut agents = None;
    for line in io::stdin().lock().lines() {
        let line = line?;
        if let Some(saved) = line.strip_prefix("restore=") {
            agents = Some(install(pair(saved)?));
        } else if let Some(input) = line.strip_prefix("event=") {
            let [topic, value] = pair(input)?;
            let event = Topic(u8::try_from(topic)?).event(value);
            for agent in agents
                .as_mut()
                .ok_or("event before initial restore record")?
            {
                agent
                    .dispatch(event, &mut Console)
                    .map_err(|e| format!("agent fault: {e:?}"))?;
            }
        } else if line.contains(" fault=") {
            return Err(format!("hardware fault in input trace: {line}").into());
        }
    }
    agents.ok_or("missing restore record")?;
    Ok(())
}
