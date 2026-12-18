use aros_universe::{Error, Request, Store, StoreConfig};
use serde_json::json;
use std::io::Read;

fn run() -> aros_universe::Result<serde_json::Value> {
    let mut args = std::env::args().skip(1);
    let mut root = None;
    let mut origin = None;
    let mut migrate = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "migrate-state" if !migrate => migrate = true,
            "--data-dir" => root = args.next(),
            "--origin" => origin = args.next(),
            _ => return Err(Error::Invalid(
                "usage: aros-universe [migrate-state] --data-dir PATH [--origin ID] < request.json"
                    .into(),
            )),
        }
    }
    let root = root.ok_or_else(|| Error::Invalid("--data-dir is required".into()))?;
    let config = match std::env::var("AROS_RESEARCH_STORAGE_JSON") {
        Ok(value) => serde_json::from_str::<StoreConfig>(&value)
            .map_err(|_| Error::Invalid("invalid AROS_RESEARCH_STORAGE_JSON".into()))?,
        Err(std::env::VarError::NotPresent) => StoreConfig::default(),
        Err(_) => return Err(Error::Invalid("invalid AROS_RESEARCH_STORAGE_JSON".into())),
    };
    if migrate {
        if origin.is_some() {
            return Err(Error::Invalid(
                "migrate-state preserves the source origin; --origin cannot override it".into(),
            ));
        }
        return Ok(serde_json::to_value(Store::migrate_sqlite_to_postgres(
            root, &config,
        )?)?);
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let request: Request = serde_json::from_str(&input)?;
    Store::open_with_storage(root, origin.as_deref(), &config)?.execute(request)
}

fn main() {
    match run() {
        Ok(result) => println!("{}", json!({"ok":true,"result":result})),
        Err(error) => {
            println!(
                "{}",
                json!({"ok":false,"error":{"code":error.code(),"message":error.to_string()}})
            );
            std::process::exit(1);
        }
    }
}
