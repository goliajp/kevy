//! `HELLO` handshake reply construction. The runtime calls
//! [`crate::KevyCommands`]'s `hello_reply_for`, which delegates here.

use kevy_resp::{
    ArgvView, RespVersion, encode_array_len, encode_bulk, encode_error, encode_integer,
    encode_map_header,
};

/// What the HELLO reply says about the connection and the server.
pub(crate) struct HelloFacts {
    pub(crate) conn_id: u64,
    pub(crate) cluster: bool,
    pub(crate) replica: bool,
}

/// `HELLO [protover [AUTH user pass] [SETNAME name]]`: the protocol to
/// switch to and the reply, refused in Redis's words when the version or
/// an option is wrong. The runtime applies the protocol (and the name)
/// only when the reply is not an error, before folding it, so a
/// `HELLO 3` ack itself goes out as a RESP3 map. kevy has no AUTH: the
/// credentials are read and ignored, as Redis's passwordless default
/// user does.
pub(crate) fn kevy_hello_reply<A: ArgvView + ?Sized>(
    args: &A,
    current_proto: RespVersion,
    facts: &HelloFacts,
) -> (RespVersion, Vec<u8>) {
    let mut out = Vec::new();
    let new_proto = match args.get(1) {
        None => current_proto,
        Some(v) => match kevy_verbs::args::arg_i64(v) {
            None => {
                encode_error(&mut out, "ERR Protocol version is not an integer or out of range");
                return (current_proto, out);
            }
            Some(2) => RespVersion::V2,
            Some(3) => RespVersion::V3,
            Some(_) => {
                encode_error(&mut out, "NOPROTO unsupported protocol version");
                return (current_proto, out);
            }
        },
    };
    if let Err(e) = check_hello_options(args) {
        encode_error(&mut out, &e);
        return (current_proto, out);
    }
    encode_hello_reply(&mut out, new_proto, facts);
    (new_proto, out)
}

/// The `AUTH user pass` / `SETNAME name` options after the version.
fn check_hello_options<A: ArgvView + ?Sized>(args: &A) -> Result<(), String> {
    let mut i = 2;
    while i < args.len() {
        let opt = &args[i];
        let need = if opt.eq_ignore_ascii_case(b"AUTH") {
            2
        } else if opt.eq_ignore_ascii_case(b"SETNAME") {
            1
        } else {
            0
        };
        if need == 0 || i + need >= args.len() {
            return Err(format!(
                "ERR Syntax error in HELLO option '{}'",
                String::from_utf8_lossy(opt)
            ));
        }
        if need == 1 && !kevy_rt::client_name_ok(&args[i + 1]) {
            return Err(
                "ERR Client names cannot contain spaces, newlines or special characters.".into()
            );
        }
        i += 1 + need;
    }
    Ok(())
}

/// Emit the HELLO ack body shaped per `proto`. RESP2: flat
/// `*14\r\n...` array-of-pairs (kept identical to the original flat
/// wire for backward-compat). RESP3: `%7\r\n...` Map with the same 7 fields.
fn encode_hello_reply(out: &mut Vec<u8>, proto: RespVersion, facts: &HelloFacts) {
    let proto_int = match proto {
        RespVersion::V2 => 2,
        RespVersion::V3 => 3,
    };
    match proto {
        RespVersion::V2 => encode_array_len(out, 14),
        RespVersion::V3 => encode_map_header(out, 7),
    }
    encode_bulk(out, b"server");
    encode_bulk(out, b"kevy");
    encode_bulk(out, b"version");
    encode_bulk(out, env!("CARGO_PKG_VERSION").as_bytes());
    encode_bulk(out, b"proto");
    encode_integer(out, proto_int);
    encode_bulk(out, b"id");
    encode_integer(out, facts.conn_id as i64);
    encode_bulk(out, b"mode");
    encode_bulk(out, if facts.cluster { b"cluster".as_slice() } else { b"standalone" });
    encode_bulk(out, b"role");
    encode_bulk(out, if facts.replica { b"replica".as_slice() } else { b"master" });
    encode_bulk(out, b"modules");
    encode_array_len(out, 0);
}
