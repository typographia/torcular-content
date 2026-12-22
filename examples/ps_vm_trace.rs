//! Small record/replay tool for the PostScript VM.
//!
//! Usage:
//!   cargo run -p torcular-content --example ps_vm_trace -- "1 2 add\n3 mul"
//!   cargo run -p torcular-content --example ps_vm_trace -- --record /tmp/trace.psrt "1 2 add"
//!   cargo run -p torcular-content --example ps_vm_trace -- --replay /tmp/trace.psrt

use std::fs;
use std::process::exit;

use torcular_content::ps_vm::{
    compile_program_spanned, parse_ps_program_spanned, ControlRegister, TraceFrame, Vm,
    VmCheckpoint, VmMode,
};

const MAGIC: &[u8; 4] = b"PSRT";

fn encode_trace(checkpoint: &[u8], frames: &[TraceFrame]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(checkpoint.len() as u32).to_le_bytes());
    out.extend_from_slice(checkpoint);
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    for frame in frames {
        out.extend_from_slice(&frame.step.to_le_bytes());
        out.extend_from_slice(&frame.proc.to_le_bytes());
        out.extend_from_slice(&frame.pc.to_le_bytes());
        out.push(frame.opcode);
        out.extend_from_slice(&frame.stack_depth.to_le_bytes());
    }
    out
}

fn decode_trace(bytes: &[u8]) -> Result<(Vec<u8>, Vec<TraceFrame>), String> {
    let mut pos = 0usize;
    let take = |pos: &mut usize, len: usize| -> Result<&[u8], String> {
        let end = pos.checked_add(len).ok_or("trace cursor overflow")?;
        let slice = bytes.get(*pos..end).ok_or("truncated trace")?;
        *pos = end;
        Ok(slice)
    };
    if take(&mut pos, 4)? != MAGIC {
        return Err("bad trace magic".to_string());
    }
    let version = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
    if version != 1 {
        return Err(format!("unsupported trace version {version}"));
    }
    let checkpoint_len = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap()) as usize;
    let checkpoint = take(&mut pos, checkpoint_len)?.to_vec();
    let frame_count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap()) as usize;
    let mut frames = Vec::with_capacity(frame_count);
    for _ in 0..frame_count {
        let step = u64::from_le_bytes(take(&mut pos, 8)?.try_into().unwrap());
        let proc = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
        let pc = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
        let opcode = take(&mut pos, 1)?[0];
        let stack_depth = u16::from_le_bytes(take(&mut pos, 2)?.try_into().unwrap());
        frames.push(TraceFrame {
            step,
            proc,
            pc,
            opcode,
            stack_depth,
        });
    }
    if pos != bytes.len() {
        return Err("trailing bytes in trace".to_string());
    }
    Ok((checkpoint, frames))
}

fn fresh_vm(source: &str) -> Result<(Vm<()>, VmCheckpoint<()>), String> {
    let (tokens, spans) = parse_ps_program_spanned(source).map_err(|error| error.to_string())?;
    let program = compile_program_spanned(&tokens, &spans);
    let mut vm = Vm::with_program((), program, VmMode::PostScript);
    vm.write_control(ControlRegister::DebugEnabled, 1)
        .map_err(|error| error.to_string())?;
    let checkpoint = vm.checkpoint();
    Ok((vm, checkpoint))
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    match args.as_slice() {
        [_, flag, path] if flag == "--replay" => {
            let bytes = fs::read(path).expect("read trace");
            let (checkpoint, expected) = decode_trace(&bytes).expect("decode trace");
            let checkpoint = VmCheckpoint::<()>::decode(&checkpoint).expect("decode checkpoint");
            let mut vm = Vm::<()>::default();
            vm.restore_checkpoint(checkpoint);
            vm.write_control(ControlRegister::DebugEnabled, 1).unwrap();
            vm.run().expect("replay run");
            let actual = vm.trace();
            if actual == expected {
                println!("replay OK: {} trace frames", actual.len());
                Ok(())
            } else {
                Err(format!(
                    "replay mismatch: expected {} frames, got {}",
                    expected.len(),
                    actual.len()
                ))
            }
        }
        [_, flag, path, source] if flag == "--record" => {
            let (mut vm, checkpoint) = fresh_vm(source)?;
            let checkpoint_bytes = checkpoint.encode().expect("encode checkpoint");
            vm.run().map_err(|error| error.to_string())?;
            let bytes = encode_trace(&checkpoint_bytes, &vm.trace());
            fs::write(path, &bytes).expect("write trace");
            println!("recorded {} trace frames to {path}", vm.trace().len());
            Ok(())
        }
        [_, source] => {
            let (mut vm, _) = fresh_vm(source)?;
            vm.run().map_err(|error| error.to_string())?;
            let trace = vm.trace();
            println!(
                "{} steps, {} trace frames, stack depth {}",
                vm.read_debug(torcular_content::ps_vm::DebugRegister::Steps),
                trace.len(),
                vm.read_debug(torcular_content::ps_vm::DebugRegister::StackDepth)
            );
            for frame in trace.iter().take(8) {
                println!(
                    "step={} proc={} pc={} opcode={} depth={}",
                    frame.step, frame.proc, frame.pc, frame.opcode, frame.stack_depth
                );
            }
            Ok(())
        }
        _ => Err("usage: ps_vm_trace [--record FILE SOURCE | --replay FILE | SOURCE]".to_string()),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        exit(1);
    }
}
