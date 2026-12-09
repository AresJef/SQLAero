//! Native contract tests independent of any target format.

use sqlaero_transcode::value::{Consumer, ScalarRef};

#[test]
fn native_facts_reach_a_non_sql_consumer_without_numeric_policy() {
    #[derive(Default)]
    struct Inspect(String);
    impl Consumer for Inspect {
        type Context = ();
        type Error = &'static str;

        fn write(&mut self, value: ScalarRef<'_>, _: &()) -> Result<(), Self::Error> {
            match value {
                ScalarRef::Float(value) => assert_eq!(value.to_bits(), (-0.0_f64).to_bits()),
                _ => return Err("unexpected scalar"),
            }
            Ok(())
        }
        fn integer_start(
            &mut self,
            negative: bool,
            bits: Option<usize>,
            _: &(),
        ) -> Result<(), Self::Error> {
            assert!(negative);
            assert_eq!(bits, Some(333));
            self.0.push('-');
            Ok(())
        }
        fn integer_fragment(&mut self, ascii: &str, _: &()) -> Result<(), Self::Error> {
            self.0.push_str(ascii);
            Ok(())
        }
        fn integer_end(&mut self, _: &()) -> Result<(), Self::Error> {
            assert_eq!(self.0, format!("-1{}", "0".repeat(100)));
            Ok(())
        }
        fn decimal_start(
            &mut self,
            _: sqlaero_transcode::decimal::Header,
            _: &(),
        ) -> Result<Option<sqlaero_transcode::decimal::Layout>, Self::Error> {
            Err("not a decimal test")
        }
        fn decimal_fragment(&mut self, _: &str, _: &()) -> Result<(), Self::Error> {
            Err("not a decimal test")
        }
        fn decimal_end(&mut self, _: &()) -> Result<(), Self::Error> {
            Err("not a decimal test")
        }
        fn text_start(&mut self, _: Option<usize>, _: &()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn text_fragment(&mut self, _: &str, _: &()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn text_end(&mut self, _: &()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn bytes_start(&mut self, _: usize, _: &()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn bytes_fragment(&mut self, _: &[u8], _: &()) -> Result<(), Self::Error> {
            Ok(())
        }
        fn bytes_end(&mut self, _: &()) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    let mut inspect = Inspect::default();
    let sink: &mut dyn Consumer<Context = (), Error = &'static str> = &mut inspect;
    sink.integer_start(true, Some(333), &()).unwrap();
    sink.integer_fragment("1", &()).unwrap();
    sink.integer_fragment(&"0".repeat(100), &()).unwrap();
    sink.integer_end(&()).unwrap();
    sink.write(ScalarRef::Float(-0.0), &()).unwrap();
}
