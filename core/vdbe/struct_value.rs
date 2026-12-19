//! The stored form of a value of a struct type: a record with one value for
//! each position of the type (see `Insn::StructField`).

use crate::alloc::TursoVecExt;
use crate::storage::sqlite3_ondisk::{read_varint, varint_len, write_varint};
use crate::types::{get_serial_type_size, SerialType};
use crate::{LimboError, Numeric, Result, Value, ValueBlob};

/// The error of a value that is not a record. It does not say that the
/// database file is damaged: the file can be sound when a client bound these
/// bytes for the column.
fn corrupt(what: &str) -> LimboError {
    LimboError::InvalidArgument(format!(
        "struct_set(): the value is not a stored value of a struct type: {what}"
    ))
}

/// `value` as a varint in `buffer`.
fn varint(buffer: &mut [u8; 9], value: u64) -> &[u8] {
    let len = write_varint(buffer, value);
    &buffer[..len]
}

/// `record` with `value` at the position `field_index`. The other values
/// keep their bytes, also the ones at the positions of dropped fields and
/// the ones after the last position that the type has. A record that is too
/// short to have the position gets NULL at each position before it.
///
/// Fails when `record` is not a record. The engine does not check the bytes
/// that a client binds for a column of a struct type, so they can be
/// anything.
pub(super) fn set_field(record: &[u8], field_index: usize, value: &Value) -> Result<ValueBlob> {
    let (header_size, header_start) =
        read_varint(record).map_err(|_| corrupt("it does not start with the size of a header"))?;
    let header_size =
        usize::try_from(header_size).map_err(|_| corrupt("the header is too large"))?;
    // The size of the header counts the bytes of the size itself.
    if header_size < header_start || header_size > record.len() {
        return Err(corrupt("the header does not fit in the value"));
    }
    let header = &record[header_start..header_size];
    let data = &record[header_size..];

    // The whole header is read, so that bytes that are no record are
    // refused. `replaced` gets the place of the serial type in the header
    // and of the bytes in the data that the value at the position has.
    let mut replaced = None;
    let mut count = 0usize;
    let mut header_offset = 0usize;
    let mut data_offset = 0usize;
    while header_offset < header.len() {
        let (serial_type, serial_len) = read_varint(&header[header_offset..])
            .map_err(|_| corrupt("the header ends inside a serial type"))?;
        let size = get_serial_type_size(serial_type)
            .map_err(|_| corrupt("the header has a serial type that no value has"))?;
        let data_end = data_offset
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| corrupt("the data is shorter than the header says"))?;
        if count == field_index {
            replaced = Some((
                header_offset..header_offset + serial_len,
                data_offset..data_end,
            ));
        }
        count += 1;
        header_offset += serial_len;
        data_offset = data_end;
    }
    // A record that is too short has the value after the values that it
    // has, and after a NULL for each position between them. NULL has the
    // serial type 0 and no bytes.
    let nulls = field_index.saturating_sub(count);
    let (in_header, in_data) =
        replaced.unwrap_or((header.len()..header.len(), data_offset..data_offset));

    let serial_type = SerialType::from(value);
    let mut serial_type_bytes = [0; 9];
    let new_serial_type = varint(&mut serial_type_bytes, serial_type.into());
    let number;
    let new_data: &[u8] = match value {
        Value::Null => &[],
        // An integer has the low bytes that its serial type says.
        Value::Numeric(Numeric::Integer(integer)) => {
            number = integer.to_be_bytes();
            &number[number.len() - serial_type.size()..]
        }
        Value::Numeric(Numeric::Float(float)) => {
            number = float.to_record_bytes();
            &number
        }
        Value::Text(text) => text.value.as_bytes(),
        Value::Blob(blob) => blob,
    };

    let serial_types_len = header.len() - in_header.len() + nulls + new_serial_type.len();
    // The size of the header counts its own bytes, so a size that needs one
    // more byte is one larger.
    let mut size_len = 1;
    while varint_len((serial_types_len + size_len) as u64) != size_len {
        size_len += 1;
    }
    let mut size_bytes = [0; 9];
    let size = varint(&mut size_bytes, (serial_types_len + size_len) as u64);
    let len = size.len() + serial_types_len + data.len() - in_data.len() + new_data.len();
    let mut out = <ValueBlob as TursoVecExt<u8>>::with_capacity(len);
    out.extend_from_slice(size);
    out.extend_from_slice(&header[..in_header.start]);
    out.resize(out.len() + nulls, 0);
    out.extend_from_slice(new_serial_type);
    out.extend_from_slice(&header[in_header.end..]);
    out.extend_from_slice(&data[..in_data.start]);
    out.extend_from_slice(new_data);
    // The bytes after the values that the header has stay too.
    out.extend_from_slice(&data[in_data.end..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ImmutableRecord;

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
    fn set_field_writes_each_value_as_a_record_does() {
        let values = [
            Value::Null,
            Value::from_i64(0),
            Value::from_i64(1),
            Value::from_i64(-1),
            Value::from_i64(127),
            Value::from_i64(-129),
            Value::from_i64(8_388_607),
            Value::from_i64(-8_388_609),
            Value::from_i64(2_147_483_648),
            Value::from_i64(-140_737_488_355_329),
            Value::from_i64(i64::MIN),
            Value::from_i64(i64::MAX),
            Value::from_f64(-1.5),
            Value::build_text(""),
            Value::build_text("text"),
            Value::from_blob(vec![0, 255]),
        ];
        let before = [Value::from_i64(7), Value::build_text("a"), Value::Null];
        for value in &values {
            for position in 0..5 {
                let mut expected = before.to_vec();
                expected.resize(expected.len().max(position + 1), Value::Null);
                expected[position] = value.clone();
                assert_eq!(
                    set_field(&record(&before), position, value).unwrap(),
                    record(&expected),
                    "{value:?} at {position}"
                );
            }
        }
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
