use mundus_vfs::{Mount, Vfs, publish};
use std::{env, io, path::PathBuf, process::ExitCode};

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: mundus-pack pack|repack <loose> <out>",
        )
    };
    let command = args.next().ok_or_else(usage)?;
    if command != "pack" && command != "repack" {
        return Err(usage());
    }
    let loose = PathBuf::from(args.next().ok_or_else(usage)?);
    let output = PathBuf::from(args.next().ok_or_else(usage)?);
    if args.next().is_some() {
        return Err(usage());
    }
    let stats = publish(&Vfs::new(vec![Mount::loose(&loose)?]), &output)?;
    println!("{stats:?}");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mundus-pack: {err}");
            ExitCode::FAILURE
        }
    }
}
