//! `rsc`: despliega y usa smart contracts en RSC Chain.

use anyhow::{bail, Context, Result};
use clap::{value_parser, Arg, ArgAction, ArgMatches, Command};
use rsc_cli::client::{Client, GAS_DEFAULT, GAS_STORE};
use rsc_cli::keyfile::Wallet;
use rsc_cli::{load_wasm, parse_contract, read_msg};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

fn gas_arg() -> Arg {
    Arg::new("gas")
        .long("gas")
        .value_parser(value_parser!(u64))
        .help("Gas máximo que aceptas pagar")
}

fn msg_arg() -> Arg {
    Arg::new("msg")
        .long("msg")
        .required(true)
        .help("Mensaje JSON, o @archivo.json")
}

fn funds_arg() -> Arg {
    Arg::new("funds")
        .long("funds")
        .value_parser(value_parser!(u128))
        .default_value("0")
        .help("Unidades mínimas (areesk) que pasan al contrato")
}

fn wasm_arg() -> Arg {
    Arg::new("wasm")
        .long("wasm")
        .required(true)
        .value_parser(value_parser!(PathBuf))
        .help("Módulo .wasm compilado")
}

fn no_gzip_arg() -> Arg {
    Arg::new("no-gzip")
        .long("no-gzip")
        .action(ArgAction::SetTrue)
        .help("No comprimir el módulo con gzip")
}

fn contract_arg() -> Arg {
    Arg::new("contract")
        .long("contract")
        .required(true)
        .help("Dirección del contrato (64 hex en minúscula)")
}

fn build() -> Command {
    Command::new("rsc")
        .version(env!("CARGO_PKG_VERSION"))
        .about("RSC Chain: herramientas para desarrolladores de contratos")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            Arg::new("rpc")
                .long("rpc")
                .global(true)
                .env("RSC_RPC")
                .default_value("http://127.0.0.1:8545")
                .help("Nodo RSC (JSON-RPC)"),
        )
        .arg(
            Arg::new("key")
                .long("key")
                .global(true)
                .env("RSC_KEY")
                .default_value("rsc-key.json")
                .value_parser(value_parser!(PathBuf))
                .help("Archivo de clave que firma las transacciones"),
        )
        .arg(
            Arg::new("wait")
                .long("wait")
                .global(true)
                .default_value("60")
                .value_parser(value_parser!(u64))
                .help("Segundos de espera máxima por la inclusión de una transacción"),
        )
        .subcommand(Command::new("keygen").about("Crea una clave nueva y muestra su dirección"))
        .subcommand(
            Command::new("whoami").about("Muestra la dirección, el saldo y el nonce de la clave"),
        )
        .subcommand(
            Command::new("contract")
                .about("Operaciones con contratos")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("store")
                        .about("Sube el código WASM y devuelve su code_id")
                        .arg(wasm_arg())
                        .arg(no_gzip_arg())
                        .arg(gas_arg()),
                )
                .subcommand(
                    Command::new("instantiate")
                        .about("Crea un contrato a partir de un code_id")
                        .arg(
                            Arg::new("code-id")
                                .long("code-id")
                                .required(true)
                                .value_parser(value_parser!(u64)),
                        )
                        .arg(Arg::new("label").long("label").required(true))
                        .arg(msg_arg())
                        .arg(funds_arg())
                        .arg(gas_arg()),
                )
                .subcommand(
                    Command::new("deploy")
                        .about("Sube el código y crea el contrato en un solo paso")
                        .arg(wasm_arg())
                        .arg(Arg::new("label").long("label").required(true))
                        .arg(msg_arg())
                        .arg(funds_arg())
                        .arg(no_gzip_arg())
                        .arg(gas_arg()),
                )
                .subcommand(
                    Command::new("execute")
                        .about("Ejecuta una acción de un contrato (cuesta gas)")
                        .arg(contract_arg())
                        .arg(msg_arg())
                        .arg(funds_arg())
                        .arg(gas_arg()),
                )
                .subcommand(
                    Command::new("query")
                        .about("Consulta de solo lectura (gratis)")
                        .arg(contract_arg())
                        .arg(msg_arg()),
                )
                .subcommand(
                    Command::new("info")
                        .about("Metadatos de un contrato")
                        .arg(Arg::new("contract").required(true)),
                )
                .subcommand(
                    Command::new("code")
                        .about("Metadatos de un código subido")
                        .arg(Arg::new("code-id").required(true).value_parser(value_parser!(u64))),
                )
                .subcommand(
                    Command::new("receipt")
                        .about("Recibo de una transacción de contrato")
                        .arg(Arg::new("tx-hash").required(true)),
                )
                .subcommand(
                    Command::new("storage")
                        .about("Lee una clave cruda (hex) del storage de un contrato")
                        .arg(Arg::new("contract").required(true))
                        .arg(Arg::new("key-hex").required(true)),
                ),
        )
}

fn main() {
    if let Err(err) = run(build().get_matches()) {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn print(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn text<'a>(m: &'a ArgMatches, name: &str) -> &'a str {
    m.get_one::<String>(name).expect("required argument").as_str()
}

fn run(matches: ArgMatches) -> Result<()> {
    let key = matches.get_one::<PathBuf>("key").expect("default").clone();
    let client = Client::new(
        text(&matches, "rpc"),
        Duration::from_secs(*matches.get_one::<u64>("wait").expect("default")),
    );
    match matches.subcommand() {
        Some(("keygen", _)) => {
            let wallet = Wallet::generate()?;
            wallet.save(&key)?;
            println!("key saved to {}", key.display());
            println!("address: {}", wallet.address());
            println!("Guard this file: whoever has it controls the account and its funds.");
            Ok(())
        }
        Some(("whoami", _)) => {
            let wallet = Wallet::load(&key)?;
            let address = wallet.address();
            let mut out = json!({ "address": address, "public_key": wallet.public_key_hex() });
            match client
                .rpc
                .call("rsc_getAccount", json!({ "account": address }))
            {
                Ok(account) => {
                    out["balance"] = account["balance"].clone();
                    out["nonce"] = account["nonce"].clone();
                }
                Err(_) => out["note"] = json!("account not found on chain yet; fund it first"),
            }
            print(&out)
        }
        Some(("contract", sub)) => contract(&client, &key, sub),
        _ => unreachable!("subcommand is required"),
    }
}

fn contract(client: &Client, key: &PathBuf, matches: &ArgMatches) -> Result<()> {
    let gas = |m: &ArgMatches, default: u64| m.get_one::<u64>("gas").copied().unwrap_or(default);
    let funds = |m: &ArgMatches| *m.get_one::<u128>("funds").expect("default");
    match matches.subcommand() {
        Some(("store", m)) => {
            let wallet = Wallet::load(key)?;
            let payload = load_wasm(
                m.get_one::<PathBuf>("wasm").expect("required"),
                !m.get_flag("no-gzip"),
            )?;
            let code_id = client.store(&wallet, payload, gas(m, GAS_STORE))?;
            print(&json!({ "code_id": code_id }))
        }
        Some(("instantiate", m)) => {
            let wallet = Wallet::load(key)?;
            let contract = client.instantiate(
                &wallet,
                *m.get_one::<u64>("code-id").expect("required"),
                text(m, "label"),
                read_msg(text(m, "msg"))?,
                funds(m),
                gas(m, GAS_DEFAULT),
            )?;
            print(&json!({ "contract": contract }))
        }
        Some(("deploy", m)) => {
            let wallet = Wallet::load(key)?;
            let payload = load_wasm(
                m.get_one::<PathBuf>("wasm").expect("required"),
                !m.get_flag("no-gzip"),
            )?;
            let msg = read_msg(text(m, "msg"))?;
            let code_id = client.store(&wallet, payload, GAS_STORE)?;
            eprintln!("\ncode stored with code_id {code_id}");
            let contract = client.instantiate(
                &wallet,
                code_id,
                text(m, "label"),
                msg,
                funds(m),
                gas(m, GAS_DEFAULT),
            )?;
            print(&json!({ "code_id": code_id, "contract": contract }))
        }
        Some(("execute", m)) => {
            let wallet = Wallet::load(key)?;
            let receipt = client.execute(
                &wallet,
                parse_contract(text(m, "contract"))?,
                read_msg(text(m, "msg"))?,
                funds(m),
                gas(m, GAS_DEFAULT),
            )?;
            print(&receipt)
        }
        Some(("query", m)) => {
            let contract = text(m, "contract");
            parse_contract(contract)?;
            let msg: Value = serde_json::from_slice(&read_msg(text(m, "msg"))?)?;
            print(&client.query(contract, msg)?)
        }
        Some(("info", m)) => {
            let contract = text(m, "contract");
            parse_contract(contract)?;
            print(
                &client
                    .rpc
                    .call("rsc_getContractInfo", json!({ "contract": contract }))?,
            )
        }
        Some(("code", m)) => print(&client.rpc.call(
            "rsc_getCodeInfo",
            json!({ "code_id": *m.get_one::<u64>("code-id").expect("required") }),
        )?),
        Some(("receipt", m)) => print(&client.receipt(text(m, "tx-hash"))?),
        Some(("storage", m)) => {
            let contract = text(m, "contract");
            let key_hex = text(m, "key-hex");
            parse_contract(contract)?;
            if key_hex.is_empty() {
                bail!("key must not be empty");
            }
            hex::decode(key_hex).context("key must be hex")?;
            print(&client.rpc.call(
                "rsc_getContractStorage",
                json!({ "contract": contract, "key": key_hex }),
            )?)
        }
        _ => unreachable!("subcommand is required"),
    }
}
