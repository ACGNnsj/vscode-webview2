use std::io::{Error, ErrorKind, Result};

fn invalid() -> Error {
    Error::new(ErrorKind::InvalidData, "invalid management RPC header")
}

fn byte(input: &mut &[u8]) -> Result<u8> {
    let (&head, tail) = input.split_first().ok_or_else(invalid)?;
    *input = tail;
    Ok(head)
}

fn expect(input: &mut &[u8], expected: u8) -> Result<()> {
    if byte(input)? == expected {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn varint(input: &mut &[u8]) -> Result<u32> {
    let mut value = 0;
    for shift in [0, 7, 14, 21, 28] {
        let part = byte(input)?;
        if shift == 28 && part > 15 {
            return Err(invalid());
        }
        value |= u32::from(part & 127) << shift;
        if part < 128 {
            return Ok(value);
        }
    }
    Err(invalid())
}

fn string<'a>(input: &mut &'a [u8]) -> Result<&'a str> {
    expect(input, 1)?;
    let size = varint(input)? as usize;
    let (text, rest) = input.split_at_checked(size).ok_or_else(invalid)?;
    *input = rest;
    std::str::from_utf8(text).map_err(|_| invalid())
}

pub fn request(mut input: &[u8]) -> Result<(u32, &str, &str)> {
    for tag in [4, 4, 6, 100, 6] {
        expect(&mut input, tag)?;
    }
    let id = varint(&mut input)?;
    let channel = string(&mut input)?;
    let method = string(&mut input)?;
    Ok((id, channel, method))
}

fn write_varint(output: &mut Vec<u8>, mut value: u32) {
    while value >= 128 {
        output.push(((value & 127) as u8) | 128);
        value >>= 7;
    }
    output.push(value as u8);
}

pub fn response(id: u32, body: Option<&serde_json::Value>) -> Result<Vec<u8>> {
    let mut output = vec![4, 2, 6, 201, 1, 6];
    write_varint(&mut output, id);
    if let Some(body) = body {
        let json = serde_json::to_vec(body)?;
        output.push(5);
        write_varint(
            &mut output,
            u32::try_from(json.len()).map_err(Error::other)?,
        );
        output.extend(json);
    } else {
        output.push(0);
    }
    Ok(output)
}
