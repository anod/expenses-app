//! One JSON request on stdin; one result on stdout, or an error and nonzero exit.
use expenses_core::{
    calculate_esop_json, forecast_json, parse_esop_workbook_json, parse_used_range_json,
};
use serde::Deserialize;
use serde_json::Value;
use std::{error::Error, io};

#[derive(Deserialize)]
struct EsopInput {
    grants: Value,
    assumptions: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkbookInput {
    dump: Value,
    fetched_at: Option<String>,
}

fn run() -> Result<(), Box<dyn Error>> {
    let mode = std::env::args()
        .nth(1)
        .ok_or("expected forecast, esop, esop-parse or workbook")?;
    let input = io::stdin().lock();
    let value = match mode.as_str() {
        "forecast" => forecast_json(serde_json::from_reader(input)?)?,
        "esop" => {
            let EsopInput {
                grants,
                assumptions,
            } = serde_json::from_reader(input)?;
            calculate_esop_json(grants, assumptions)?
        }
        "esop-parse" => parse_esop_workbook_json(serde_json::from_reader(input)?)?,
        "workbook" => {
            let WorkbookInput { dump, fetched_at } = serde_json::from_reader(input)?;
            parse_used_range_json(dump, fetched_at.as_deref())?
        }
        _ => return Err(format!("unknown fixture mode: {mode}").into()),
    };
    serde_json::to_writer(io::stdout().lock(), &value)?;
    println!();
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}
