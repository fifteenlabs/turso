//! The stored form of a value of a struct type: a record with one value for
//! each position of the type (see `Insn::StructField`).

use crate::storage::sqlite3_ondisk::{read_varint, varint_len, write_varint_to_vec};
use crate::types::{get_serial_type_size, ImmutableRecord};
use crate::{LimboError, Result, Value};

/// The error of a value that is not a record. It does not say that the
/// database file is damaged: the file can be sound when a client bound these
/// bytes for the column.
fn corrupt(what: &str) -> LimboError {
    LimboError::InvalidArgument(format!(
        "struct_set(): the value is not a stored value of a struct type: {what}"
    ))
}

/// `record` with `value` at the position `field_index`. The other values
/// keep their bytes, also the ones at the positions of dropped fields and
/// the ones after the last position that the type has. A record that is too
/// short to have the position gets NULL at each position before it.
///
/// Fails when `record` is not a record. The engine does not check the bytes
/// that a client binds for a column of a struct type, so they can be
/// anything.
pub(super) fn set_field(record: &[u8], field_index: usize, value: &Value) -> Result<Vec<u8>> {
    let (header_size, header_start) =
        read_varint(record).map_err(|_| corrupt("it does not start with the size of a header"))?;
    let header_size =
        usize::try_from(header_size).map_err(|_| corrupt("the header is too large"))?;
    // The size of the header counts the bytes of the size itself.
    if header_size < header_start || header_size > record.len() {
        return Err(corrupt("the header does not fit in the value"));
    }
    let mut header = &record[header_start..header_size];
    let data = &record[header_size..];

    // The serial type of each value, as its bytes in the header, and the
    // bytes of the value in the data.
    let mut values: Vec<(&[u8], &[u8])> = Vec::new();
    let mut data_offset = 0usize;
    while !header.is_empty() {
        let (serial_type, serial_len) =
            read_varint(header).map_err(|_| corrupt("the header ends inside a serial type"))?;
        let size = get_serial_type_size(serial_type)
            .map_err(|_| corrupt("the header has a serial type that no value has"))?;
        let data_end = data_offset
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| corrupt("the data is shorter than the header says"))?;
        values.push((&header[..serial_len], &data[data_offset..data_end]));
        header = &header[serial_len..];
        data_offset = data_end;
    }
    let after_values = &data[data_offset..];

    // The record of the new value alone gives its serial type and its bytes.
    let single = ImmutableRecord::from_values(std::slice::from_ref(value), 1)?;
    let single = single.get_payload();
    let (single_header_size, single_header_start) = read_varint(single)?;
    let single_header_size = single_header_size as usize;
    let new_value = (
        &single[single_header_start..single_header_size],
        &single[single_header_size..],
    );

    // NULL has the serial type 0 and no bytes.
    const NULL: (&[u8], &[u8]) = (&[0], &[]);
    let count = values.len().max(field_index + 1);
    let value_at = |position: usize| {
        if position == field_index {
            new_value
        } else {
            values.get(position).copied().unwrap_or(NULL)
        }
    };
    let serial_types_len: usize = (0..count).map(|position| value_at(position).0.len()).sum();
    let data_len: usize = (0..count).map(|position| value_at(position).1.len()).sum();
    // The size of the header counts its own bytes, so a size that needs one
    // more byte is one larger.
    let mut size_len = 1;
    while varint_len((serial_types_len + size_len) as u64) != size_len {
        size_len += 1;
    }
    let mut out = Vec::with_capacity(size_len + serial_types_len + data_len + after_values.len());
    write_varint_to_vec((serial_types_len + size_len) as u64, &mut out);
    for position in 0..count {
        out.extend_from_slice(value_at(position).0);
    }
    for position in 0..count {
        out.extend_from_slice(value_at(position).1);
    }
    out.extend_from_slice(after_values);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(values: &[Value]) -> Vec<u8> {
        ImmutableRecord::from_values(values, values.len())
            .unwrap()
            .get_payload()
            .to_vec()
    }

    #[test]
    fn set_field_replaces_one_value_and_keeps_the_bytes_of_the_others() {
        // The integer 1 with the serial type of a 64-bit integer, which the
        // engine does not write: the bytes must stay as they are.
        let wide = [3, 6, 15, 0, 0, 0, 0, 0, 0, 0, 1, b'a'];
        let changed = set_field(&wide, 1, &Value::build_text("xyz")).unwrap();
        assert_eq!(
            changed,
            [3, 6, 19, 0, 0, 0, 0, 0, 0, 0, 1, b'x', b'y', b'z']
        );
    }

    #[test]
    fn set_field_pads_a_short_record_with_null() {
        let short = record(&[Value::from_i64(7)]);
        let changed = set_field(&short, 3, &Value::from_i64(5)).unwrap();
        assert_eq!(
            changed,
            record(&[
                Value::from_i64(7),
                Value::Null,
                Value::Null,
                Value::from_i64(5)
            ])
        );
    }

    #[test]
    fn set_field_grows_the_size_of_the_header_by_a_byte() {
        // 126 values: the header has 127 bytes, the largest that one byte
        // of size says. One more value needs a size of two bytes.
        let values = vec![Value::Null; 126];
        let changed = set_field(&record(&values), 126, &Value::Null).unwrap();
        assert_eq!(changed, record(&vec![Value::Null; 127]));
        assert_eq!(&changed[..2], [0x81, 0x01]);
    }

    #[test]
    fn set_field_refuses_bytes_that_are_not_a_record() {
        for bytes in [
            &[][..],
            &[0][..],
            &[5, 1][..],
            &[2, 1][..],
            &[2, 20][..],
            &[0xFF, 0xFF][..],
            &[2, 10][..],
        ] {
            assert!(
                set_field(bytes, 0, &Value::Null).is_err(),
                "{bytes:?} was accepted"
            );
        }
    }
}
