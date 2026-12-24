//! Numbers as people write them.

use std::fmt::Display;
use std::io::Cursor;

use serde::Serialize;
use serde::ser::{
    Impossible, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
};
use serde_json::ser::{CompactFormatter, Formatter};
use serde_json::value::Serializer as ValueSerializer;
use serde_json::{Error, Map, Value, json};

const NUMBER_TOKEN: &str = "$serde_json::private::Number";
const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

/// `value` as JSON with each `f32` as it was written: 0.6, not the
/// 0.6000000238418579 that `serde_json::to_value` and `json!` widen it to.
pub fn to_json(value: impl Serialize) -> serde_json::Result<Value> {
    value.serialize(ShortSerializer)
}

/// Shortest round-trip decimal for a finite `f32`, parsed back as `f64`, using
/// `serde_json`'s own float formatter in a stack buffer (no heap allocation).
fn short_f32(value: f32) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    let mut buf = [0u8; 32];
    let len = {
        let mut out = Cursor::new(&mut buf[..]);
        CompactFormatter.write_f32(&mut out, value).ok()?;
        out.position() as usize
    };
    std::str::from_utf8(&buf[..len]).ok()?.parse::<f64>().ok()
}

macro_rules! forward_value {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(
            #[inline]
            fn $method(self, v: $ty) -> serde_json::Result<Value> {
                ValueSerializer.$method(v)
            }
        )*
    };
}

/// Like `serde_json::value::Serializer`, except `f32` goes through its
/// shortest decimal text into `f64` instead of widening binary32 directly.
struct ShortSerializer;

impl Serializer for ShortSerializer {
    type Ok = Value;
    type Error = Error;
    type SerializeSeq = ShortSeq;
    type SerializeTuple = ShortSeq;
    type SerializeTupleStruct = ShortSeq;
    type SerializeTupleVariant = ShortTupleVariant;
    type SerializeMap = ShortMap;
    type SerializeStruct = ShortStruct;
    type SerializeStructVariant = ShortStructVariant;

    forward_value! {
        serialize_bool(bool),
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_i128(i128),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_u128(u128),
        serialize_f64(f64),
        serialize_char(char),
        serialize_str(&str),
        serialize_bytes(&[u8]),
    }

    #[inline]
    fn serialize_f32(self, v: f32) -> serde_json::Result<Value> {
        match short_f32(v) {
            Some(short) => ValueSerializer.serialize_f64(short),
            None => Ok(Value::Null),
        }
    }

    #[inline]
    fn serialize_none(self) -> serde_json::Result<Value> {
        ValueSerializer.serialize_none()
    }

    #[inline]
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> serde_json::Result<Value> {
        value.serialize(self)
    }

    #[inline]
    fn serialize_unit(self) -> serde_json::Result<Value> {
        ValueSerializer.serialize_unit()
    }

    #[inline]
    fn serialize_unit_struct(self, name: &'static str) -> serde_json::Result<Value> {
        ValueSerializer.serialize_unit_struct(name)
    }

    #[inline]
    fn serialize_unit_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
    ) -> serde_json::Result<Value> {
        ValueSerializer.serialize_unit_variant(name, variant_index, variant)
    }

    #[inline]
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> serde_json::Result<Value> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> serde_json::Result<Value> {
        let mut map = Map::new();
        map.insert(String::from(variant), value.serialize(self)?);
        Ok(Value::Object(map))
    }

    fn serialize_seq(self, len: Option<usize>) -> serde_json::Result<Self::SerializeSeq> {
        Ok(ShortSeq(Vec::with_capacity(len.unwrap_or(0))))
    }

    fn serialize_tuple(self, len: usize) -> serde_json::Result<Self::SerializeTuple> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> serde_json::Result<Self::SerializeTupleStruct> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> serde_json::Result<Self::SerializeTupleVariant> {
        Ok(ShortTupleVariant {
            name: String::from(variant),
            vec: Vec::with_capacity(len),
        })
    }

    fn serialize_map(self, len: Option<usize>) -> serde_json::Result<Self::SerializeMap> {
        Ok(ShortMap {
            map: Map::with_capacity(len.unwrap_or(0)),
            next_key: None,
        })
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> serde_json::Result<Self::SerializeStruct> {
        if matches!(name, NUMBER_TOKEN | RAW_VALUE_TOKEN) {
            ValueSerializer
                .serialize_struct(name, len)
                .map(ShortStruct::Passthrough)
        } else {
            Ok(ShortStruct::Map(Map::with_capacity(len)))
        }
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> serde_json::Result<Self::SerializeStructVariant> {
        Ok(ShortStructVariant {
            name: String::from(variant),
            map: Map::with_capacity(len),
        })
    }

    fn collect_str<T: ?Sized + Display>(self, value: &T) -> serde_json::Result<Value> {
        ValueSerializer.collect_str(value)
    }
}

struct ShortSeq(Vec<Value>);

impl SerializeSeq for ShortSeq {
    type Ok = Value;
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> serde_json::Result<()> {
        self.0.push(value.serialize(ShortSerializer)?);
        Ok(())
    }

    fn end(self) -> serde_json::Result<Value> {
        Ok(Value::Array(self.0))
    }
}

impl SerializeTuple for ShortSeq {
    type Ok = Value;
    type Error = Error;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> serde_json::Result<()> {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> serde_json::Result<Value> {
        SerializeSeq::end(self)
    }
}

impl SerializeTupleStruct for ShortSeq {
    type Ok = Value;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> serde_json::Result<()> {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> serde_json::Result<Value> {
        SerializeSeq::end(self)
    }
}

struct ShortTupleVariant {
    name: String,
    vec: Vec<Value>,
}

impl SerializeTupleVariant for ShortTupleVariant {
    type Ok = Value;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> serde_json::Result<()> {
        self.vec.push(value.serialize(ShortSerializer)?);
        Ok(())
    }

    fn end(self) -> serde_json::Result<Value> {
        let mut object = Map::new();
        object.insert(self.name, Value::Array(self.vec));
        Ok(Value::Object(object))
    }
}

struct ShortMap {
    map: Map<String, Value>,
    next_key: Option<String>,
}

impl SerializeMap for ShortMap {
    type Ok = Value;
    type Error = Error;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> serde_json::Result<()> {
        self.next_key = Some(key.serialize(KeySerializer)?);
        Ok(())
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> serde_json::Result<()> {
        let key = self
            .next_key
            .take()
            .expect("serialize_value called before serialize_key");
        self.map.insert(key, value.serialize(ShortSerializer)?);
        Ok(())
    }

    fn serialize_entry<K: ?Sized + Serialize, V: ?Sized + Serialize>(
        &mut self,
        key: &K,
        value: &V,
    ) -> serde_json::Result<()> {
        let key = key.serialize(KeySerializer)?;
        let value = value.serialize(ShortSerializer)?;
        self.map.insert(key, value);
        Ok(())
    }

    fn end(self) -> serde_json::Result<Value> {
        Ok(Value::Object(self.map))
    }
}

enum ShortStruct {
    Map(Map<String, Value>),
    Passthrough(<ValueSerializer as Serializer>::SerializeStruct),
}

impl SerializeStruct for ShortStruct {
    type Ok = Value;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> serde_json::Result<()> {
        match self {
            Self::Map(map) => {
                map.insert(String::from(key), value.serialize(ShortSerializer)?);
                Ok(())
            }
            Self::Passthrough(inner) => inner.serialize_field(key, value),
        }
    }

    fn end(self) -> serde_json::Result<Value> {
        match self {
            Self::Map(map) => Ok(Value::Object(map)),
            Self::Passthrough(inner) => SerializeStruct::end(inner),
        }
    }
}

struct ShortStructVariant {
    name: String,
    map: Map<String, Value>,
}

impl SerializeStructVariant for ShortStructVariant {
    type Ok = Value;
    type Error = Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> serde_json::Result<()> {
        self.map
            .insert(String::from(key), value.serialize(ShortSerializer)?);
        Ok(())
    }

    fn end(self) -> serde_json::Result<Value> {
        let mut object = Map::new();
        object.insert(self.name, Value::Object(self.map));
        Ok(Value::Object(object))
    }
}

fn json_map_key<T: ?Sized + Serialize>(key: &T) -> serde_json::Result<String> {
    let mut map = ValueSerializer.serialize_map(Some(1))?;
    map.serialize_entry(key, &())?;
    match SerializeMap::end(map)? {
        Value::Object(map) => Ok(map.into_iter().next().expect("inserted one key").0),
        _ => unreachable!("serialize_map always produces an object"),
    }
}

fn key_must_be_a_string() -> Error {
    json_map_key(&()).expect_err("unit is not a valid JSON map key")
}

macro_rules! key_display {
    ($($method:ident($ty:ty)),* $(,)?) => {
        $(
            fn $method(self, v: $ty) -> serde_json::Result<String> {
                Ok(v.to_string())
            }
        )*
    };
}

struct KeySerializer;

impl Serializer for KeySerializer {
    type Ok = String;
    type Error = Error;
    type SerializeSeq = Impossible<String, Error>;
    type SerializeTuple = Impossible<String, Error>;
    type SerializeTupleStruct = Impossible<String, Error>;
    type SerializeTupleVariant = Impossible<String, Error>;
    type SerializeMap = Impossible<String, Error>;
    type SerializeStruct = Impossible<String, Error>;
    type SerializeStructVariant = Impossible<String, Error>;

    key_display! {
        serialize_i8(i8),
        serialize_i16(i16),
        serialize_i32(i32),
        serialize_i64(i64),
        serialize_i128(i128),
        serialize_u8(u8),
        serialize_u16(u16),
        serialize_u32(u32),
        serialize_u64(u64),
        serialize_u128(u128),
        serialize_char(char),
    }

    fn serialize_bool(self, v: bool) -> serde_json::Result<String> {
        Ok(if v { "true" } else { "false" }.to_owned())
    }

    fn serialize_f32(self, v: f32) -> serde_json::Result<String> {
        json_map_key(&v)
    }

    fn serialize_f64(self, v: f64) -> serde_json::Result<String> {
        json_map_key(&v)
    }

    #[inline]
    fn serialize_str(self, v: &str) -> serde_json::Result<String> {
        Ok(v.to_owned())
    }

    fn serialize_bytes(self, _v: &[u8]) -> serde_json::Result<String> {
        Err(key_must_be_a_string())
    }

    fn serialize_none(self) -> serde_json::Result<String> {
        Err(key_must_be_a_string())
    }

    fn serialize_some<T: ?Sized + Serialize>(self, _value: &T) -> serde_json::Result<String> {
        Err(key_must_be_a_string())
    }

    fn serialize_unit(self) -> serde_json::Result<String> {
        Err(key_must_be_a_string())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> serde_json::Result<String> {
        Err(key_must_be_a_string())
    }

    #[inline]
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> serde_json::Result<String> {
        Ok(variant.to_owned())
    }

    #[inline]
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> serde_json::Result<String> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> serde_json::Result<String> {
        Err(key_must_be_a_string())
    }

    fn serialize_seq(self, _len: Option<usize>) -> serde_json::Result<Self::SerializeSeq> {
        Err(key_must_be_a_string())
    }

    fn serialize_tuple(self, _len: usize) -> serde_json::Result<Self::SerializeTuple> {
        Err(key_must_be_a_string())
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> serde_json::Result<Self::SerializeTupleStruct> {
        Err(key_must_be_a_string())
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> serde_json::Result<Self::SerializeTupleVariant> {
        Err(key_must_be_a_string())
    }

    fn serialize_map(self, _len: Option<usize>) -> serde_json::Result<Self::SerializeMap> {
        Err(key_must_be_a_string())
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> serde_json::Result<Self::SerializeStruct> {
        Err(key_must_be_a_string())
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> serde_json::Result<Self::SerializeStructVariant> {
        Err(key_must_be_a_string())
    }

    fn collect_str<T: ?Sized + Display>(self, value: &T) -> serde_json::Result<String> {
        Ok(value.to_string())
    }
}

/// The same for a `value` that was widened already.
pub fn as_written(value: Value) -> Value {
    match value {
        Value::Number(n) if n.is_f64() => {
            let long = n.as_f64().filter(|long| f64::from(*long as f32) == *long);
            match long.and_then(|long| short_f32(long as f32)) {
                Some(short) => json!(short),
                None => Value::Number(n),
            }
        }
        Value::Array(items) => items.into_iter().map(as_written).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(field, value)| (field, as_written(value)))
            .collect(),
        other => other,
    }
}

/// `one` or its plural, for `n` of them.
pub fn plural<N: PartialEq + From<u8>>(n: N, one: &str) -> String {
    if n == N::from(1) {
        one.into()
    } else {
        format!("{one}s")
    }
}

/// "1 scene", "2 scenes".
pub fn counted<N: Display + Copy + PartialEq + From<u8>>(n: N, one: &str) -> String {
    format!("{n} {}", plural(n, one))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn via_text(value: &impl Serialize) -> Value {
        serde_json::from_slice(&serde_json::to_vec(value).unwrap()).unwrap()
    }

    #[test]
    fn numbers_read_as_written() {
        let json = to_json([0.6f32, 0.1, -12.5, 1.0]).unwrap();
        assert_eq!(json.to_string(), "[0.6,0.1,-12.5,1.0]");
        let long = 0.1f64 + 0.2;
        assert_eq!(to_json(long).unwrap().as_f64(), Some(long));
        assert_eq!(as_written(json!([0.6f32, long, 3])), json!([0.6, long, 3]));
        assert_eq!(counted(0u64, "scene"), "0 scenes");
        assert_eq!(counted(1u32, "scene"), "1 scene");
        assert_eq!(counted(2usize, "scene"), "2 scenes");
    }

    #[test]
    fn to_json_matches_text_round_trip_for_edge_floats_and_shapes() {
        let floats = [
            0.0_f32,
            -0.0_f32,
            0.1_f32,
            0.6_f32,
            1.0_f32,
            -12.5_f32,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MIN,
            f32::MAX,
            f32::MIN_POSITIVE,
            f32::from_bits(1),
        ];
        for f in floats {
            let got = to_json(f).unwrap();
            let want = via_text(&f);
            assert_eq!(got, want, "{f:?}");
            assert_eq!(got.to_string(), want.to_string(), "{f:?}");
        }
        assert_eq!(to_json(-0.0_f32).unwrap().to_string(), "-0.0");
        assert_eq!(to_json(f32::NAN).unwrap(), Value::Null);
        assert_eq!(to_json(f32::INFINITY).unwrap(), Value::Null);
        assert_eq!(to_json(f32::NEG_INFINITY).unwrap(), Value::Null);
        // Genuine f64 values are not shortened as f32.
        let widened = f64::from(0.6_f32);
        assert_eq!(to_json(widened).unwrap().as_f64(), Some(widened));
        assert_eq!(to_json(f64::NAN).unwrap(), Value::Null);

        #[derive(Serialize)]
        struct Unit;
        #[derive(Serialize)]
        struct Newtype(f32);
        #[derive(Serialize)]
        struct Pair(f32, f64);
        #[derive(Serialize)]
        struct Flat {
            gain: f32,
        }
        #[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
        enum Key {
            Alpha,
        }
        #[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
        struct KeyWrap(&'static str);
        #[derive(Serialize)]
        enum Choice {
            Empty,
            One(f32),
            Two(f32, &'static str),
            Named { x: f32, y: Option<f32> },
        }
        #[derive(Serialize)]
        #[serde(tag = "kind")]
        enum Tagged {
            Item { opacity: f32 },
        }
        struct Bytes(&'static [u8]);
        impl Serialize for Bytes {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_bytes(self.0)
            }
        }
        struct FloatKeyMap(f32);
        impl Serialize for FloatKeyMap {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut map = s.serialize_map(Some(1))?;
                map.serialize_key(&self.0)?;
                map.serialize_value(&0.1_f32)?;
                SerializeMap::end(map)
            }
        }
        #[derive(Serialize)]
        struct Sample {
            unit: Unit,
            newtype: Newtype,
            pair: Pair,
            tuple: (f32, Option<f32>, Option<f32>, i128, u128, char, bool),
            seq: Vec<f32>,
            choices: Vec<Choice>,
            tagged: Tagged,
            bytes: Bytes,
            str_map: BTreeMap<&'static str, f32>,
            int_map: BTreeMap<i32, f32>,
            bool_map: BTreeMap<bool, f32>,
            enum_map: BTreeMap<Key, f32>,
            wrap_map: BTreeMap<KeyWrap, f32>,
            float_map: FloatKeyMap,
            raw_value: Value,
            #[serde(flatten)]
            flat: Flat,
        }

        let sample = Sample {
            unit: Unit,
            newtype: Newtype(0.2),
            pair: Pair(0.3, 0.1 + 0.2),
            tuple: (0.1, Some(0.6), None, -42, 42, 'x', true),
            seq: vec![0.1, -0.0, 1.0, f32::NAN],
            choices: vec![
                Choice::Empty,
                Choice::One(0.1),
                Choice::Two(0.2, "ok"),
                Choice::Named {
                    x: 0.3,
                    y: Some(0.4),
                },
            ],
            tagged: Tagged::Item { opacity: 0.6 },
            bytes: Bytes(&[1, 2, 3]),
            str_map: BTreeMap::from([("a", 0.1), ("b", 0.6)]),
            int_map: BTreeMap::from([(-1, 0.1), (2, 0.2)]),
            bool_map: BTreeMap::from([(true, 0.1)]),
            enum_map: BTreeMap::from([(Key::Alpha, 0.1)]),
            wrap_map: BTreeMap::from([(KeyWrap("k"), 0.1)]),
            float_map: FloatKeyMap(0.5),
            raw_value: json!({ "n": 7, "f": widened }),
            flat: Flat { gain: 0.6 },
        };
        let got = to_json(&sample).unwrap();
        let want = via_text(&sample);
        assert_eq!(got, want);
        assert_eq!(got.to_string(), want.to_string());

        let bad_key = BTreeMap::from([((1, 2), 0.1_f32)]);
        assert!(to_json(bad_key).is_err());
        assert!(to_json(FloatKeyMap(f32::NAN)).is_err());
    }
}
