//! Keys and pointer from outside, compared with what the guest's kernel and console report.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use qemu_mcp_core::backend::{Button, Pointer, on};
use qemu_mcp_core::config::Config;
use qemu_mcp_core::guest::Guest;
use qemu_mcp_core::input;
use qemu_mcp_core::tools::screen::type_on_host;
use qemu_mcp_core::vm::Vm;

use crate::{running, sh};

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;

#[derive(Debug, Clone, PartialEq)]
struct Event {
    device: String,
    kind: u16,
    code: u16,
    value: i32,
}

/// Everything that reaches `/dev/input` during `act`.
async fn events(guest: &Guest, act: impl AsyncFnOnce() -> Result<()>) -> Result<Vec<Event>> {
    let record = "rm -f /tmp/events; nohup qemu-mcp-test-helper events /tmp/events > /dev/null 2>&1 & \
                  until grep -q ready /tmp/events 2> /dev/null; do sleep 0.02; done";
    sh(guest, record).await?;
    let result = act().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let text = sh(guest, "pkill -f '[h]elper events'; cat /tmp/events").await?;
    result?;
    text.lines()
        .map(|line| {
            let mut parts = line.split('\t').skip(1);
            let mut next = || parts.next().context("a short line");
            let (device, kind) = (next()?.to_owned(), next()?);
            if kind == "ready" {
                return Ok(None);
            }
            Ok(Some(Event { device, kind: kind.parse()?, code: next()?.parse()?, value: next()?.parse()? }))
        })
        .filter_map(Result::transpose)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn every_character_arrives() -> Result<()> {
    check_characters(&*running("bios").await?, "bios").await
}

pub async fn check_characters(guest: &Guest, name: &str) -> Result<()> {
    let config = Config::load()?;
    let (name, vm_config) = config.pick(Some(name))?;
    let vm = Vm::new(name, vm_config, config.into())?;
    let read = "stty raw -echo; exec cat > /tmp/typed";
    sh(guest, &format!("rm -f /tmp/typed; openvt -f -c 5 -s -- sh -c '{read}'; sleep 0.5")).await?;
    let text: String = (' '..='~').chain("\n\taAbB  !!".chars()).collect();
    let begin = Instant::now();
    type_on_host(&vm, &text).await?;
    let per_key = begin.elapsed().as_millis() / text.len() as u128;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let typed = sh(guest, "cat /tmp/typed").await?;
    sh(guest, "fuser -k /dev/tty5; chvt 1; true").await?;
    println!("typed {} characters, {per_key} ms each", text.len());
    assert_eq!(typed, text.replace('\n', "\r"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn every_named_key_arrives() -> Result<()> {
    check_named_keys(&*running("bios").await?).await
}

pub async fn check_named_keys(guest: &Guest) -> Result<()> {
    // Twice "scrolllock", because the first one stops the console.
    let names = "ctrl rctrl shift rshift alt altgr win menu enter esc tab space backspace delete insert home end pageup \
                 pagedown up down left right capslock numlock scrolllock scrolllock printscreen pause plus minus f1 f9 \
                 f10 f11 f12 ctrl+shift+esc win+r ctrl+a ctrl+alt+a";
    let mut wrong = Vec::new();
    for name in names.split_whitespace() {
        let codes = input::parse_chord(name)?;
        let wanted = codes.clone();
        let seen = events(guest, async || {
            on(&guest.backend, move |b| b.keys(&codes, 60)).await?;
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(())
        })
        .await?;
        let of = |value| -> Vec<u16> {
            seen.iter().filter(|e| e.kind == EV_KEY && e.value == value).map(|e| e.code).collect()
        };
        let (down, mut up) = (of(1), of(0));
        up.reverse();
        if down != wanted || up != wanted {
            wrong.push(format!("{name}: wanted {wanted:?}, pressed {down:?}, released {up:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn the_pointer_hits_every_pixel() -> Result<()> {
    check_pointer(&*running("bios").await?).await
}

pub async fn check_pointer(guest: &Guest) -> Result<()> {
    let screen = on(&guest.backend, |b| b.screenshot()).await?.dimensions();
    let points = [(0, 0), (1, 1), (2, 3), (299, 301), (640, 400), (screen.0 as i32 - 1, screen.1 as i32 - 1)];
    let seen = events(guest, async || {
        for (x, y) in points {
            let to = Pointer::Move { x: input::absolute(x, screen.0), y: input::absolute(y, screen.1) };
            on(&guest.backend, move |b| b.pointer(&[to])).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Ok(())
    })
    .await?;
    // How libinput and Windows turn the 0..=32767 of the tablet into pixels. A plain QEMU also
    // has the mouse of VMware, which counts to 65535.
    let pixel = |e: &Event, size: u32| {
        let steps = if e.device.contains("VMMouse") { 65536 } else { 32768 };
        (i64::from(e.value) * i64::from(size) / steps) as i32
    };
    let axis = |code: u16, size| -> Vec<i32> {
        seen.iter().filter(|e| e.kind == EV_ABS && e.code == code).map(|e| pixel(e, size)).collect()
    };
    let mut xs: Vec<i32> = points.iter().map(|p| p.0).collect();
    let mut ys: Vec<i32> = points.iter().map(|p| p.1).collect();
    // The kernel says nothing about an axis that has not moved.
    for (wanted, seen) in [(&mut xs, axis(0, screen.0)), (&mut ys, axis(1, screen.1))] {
        if seen.len() + 1 == wanted.len() {
            wanted.remove(0);
        }
        assert_eq!(*wanted, seen);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs tests/linux-vm"]
async fn buttons_and_wheel_arrive() -> Result<()> {
    check_buttons(&*running("bios").await?).await
}

pub async fn check_buttons(guest: &Guest) -> Result<()> {
    let press = |button| [Pointer::Button { button, down: true }, Pointer::Button { button, down: false }];
    let seen = events(guest, async || {
        for button in [Button::Left, Button::Middle, Button::Right, Button::WheelUp, Button::WheelDown] {
            for event in press(button) {
                on(&guest.backend, move |b| b.pointer(&[event])).await?;
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
        Ok(())
    })
    .await?;
    let keys: Vec<(u16, i32)> = seen.iter().filter(|e| e.kind == EV_KEY).map(|e| (e.code, e.value)).collect();
    assert_eq!(keys, [(272, 1), (272, 0), (274, 1), (274, 0), (273, 1), (273, 0)]);
    let wheel: Vec<i32> = seen.iter().filter(|e| e.kind == EV_REL && e.code == 8).map(|e| e.value).collect();
    assert_eq!(wheel, [1, -1]);
    Ok(())
}
