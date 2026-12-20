//! Stands in for the cf CLI in the tests of `src/main.rs`, which compile it.
//! Never talks to a server; what it leaves behind goes to `$CF_HOME`.

use std::{env, fs, process::exit, thread::sleep, time::Duration};

fn page(name: &str, next: Option<&str>) {
    let next = next.map_or("null".to_string(), |path| {
        format!(r#"{{"href": "https://api.example.com{path}"}}"#)
    });
    println!(
        r#"{{"resources": [{{"guid": "guid-{name}", "name": "{name}"}}], "pagination": {{"next": {next}}}}}"#
    );
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mark = |name: &str| fs::write(format!("{}/{name}", env::var("CF_HOME").unwrap()), "");
    match args[0].as_str() {
        "--version" => println!("cf-ts 9.9.9"),
        "curl" => match args[1].as_str() {
            "/v3/page-1" => page("a", Some("/v3/page-2")),
            "/v3/page-2" => page("b", None),
            "/v3/cycle-1" => page("a", Some("/v3/cycle-2")),
            "/v3/cycle-2" => page("b", Some("/v3/cycle-1")),
            "/v3/hang" => sleep(Duration::from_secs(60)),
            "/v3/logged-out" => {
                eprintln!("Not logged in. Use 'cf login' to log in.");
                exit(1);
            }
            // Like the real one, writes its config when it ends.
            path if path.contains("=slow-org&") => {
                mark("started").unwrap();
                sleep(Duration::from_secs(2));
                mark("config-written").unwrap();
                page("slow", None);
            }
            _ => page("dev", None),
        },
        // Fails after what may have been a login that worked.
        "login" => exit(1),
        other => panic!("unexpected cf {other}"),
    }
}
