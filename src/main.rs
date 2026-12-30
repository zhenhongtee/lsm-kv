use std::path::PathBuf;
use std::process::ExitCode;

use lsm_kv::store::Store;

fn usage() -> ! {
    eprintln!("usage: lsm-kv --dir <path> <put|get|delete|scan> [args]");
    eprintln!("  put <key> <value>     set key (keys/values are raw bytes of the arg)");
    eprintln!("  get <key>             print value, exit 1 if absent");
    eprintln!("  delete <key>          remove key");
    eprintln!("  scan [start] [end]    print live key/value pairs in order");
    std::process::exit(2);
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut dir = PathBuf::from(".");
    let mut cmd_args: Vec<String> = Vec::new();

    while let Some(a) = args.next() {
        if a == "--dir" {
            match args.next() {
                Some(d) => dir = PathBuf::from(d),
                None => usage(),
            }
        } else {
            cmd_args.push(a);
        }
    }
    if cmd_args.is_empty() {
        usage();
    }

    let mut store = match Store::open(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("open {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
    };

    let result = match cmd_args[0].as_str() {
        "put" if cmd_args.len() == 3 => store
            .put(cmd_args[1].as_bytes(), cmd_args[2].as_bytes())
            .map(|_| println!("ok")),
        "get" if cmd_args.len() == 2 => match store.get(cmd_args[1].as_bytes()) {
            Some(v) => {
                println!("{}", String::from_utf8_lossy(v));
                Ok(())
            }
            None => {
                eprintln!("not found");
                std::process::exit(1);
            }
        },
        "delete" if cmd_args.len() == 2 => {
            store.delete(cmd_args[1].as_bytes()).map(|_| println!("ok"))
        }
        "scan" if cmd_args.len() <= 3 => {
            let start = cmd_args.get(1).map(|s| s.as_bytes()).unwrap_or(b"");
            let end = cmd_args.get(2).map(|s| s.as_bytes());
            for (k, v) in store.scan(start, end) {
                println!(
                    "{}\t{}",
                    String::from_utf8_lossy(k),
                    String::from_utf8_lossy(v)
                );
            }
            Ok(())
        }
        _ => usage(),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
