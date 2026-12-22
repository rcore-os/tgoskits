// SPDX-License-Identifier: Apache-2.0 OR MIT
//
// Documented bitfield expansion adapted from tock-registers 0.10.1.
// Original `register_bitfields!` and `register_bitmasks!` macros:
// Copyright Tock Contributors 2022, licensed under Apache-2.0 OR MIT.
//
// This local specialization only supports the explicit
// `OFFSET(...) NUMBITS(...) $values` field syntax used by this crate.
// Naming expectations are limited to generated declarations whose GIC
// architectural identifiers inherently violate Rust naming conventions.

/// Defines documented register bitfields with the same public layout and
/// trait implementations as `tock_registers::register_bitfields!`.
macro_rules! documented_bitfields {
    {
        @pascal_fields
        $valtype:ident,
        $(
            $(#[$reg_attr:meta])*
            $vis:vis $reg:ident [
                $(
                    $(#[$field_attr:meta])*
                    $field:ident OFFSET($offset:expr) NUMBITS($numbits:expr) $values:tt,
                )*
            ]
        ),* $(,)?
    } => {
        $(
            #[expect(
                non_snake_case,
                reason = "matches the GIC architectural register name"
            )]
            $(#[$reg_attr])*
            $vis mod $reg {
                #[derive(Clone, Copy)]
                #[doc = concat!(
                    "Register-long-name marker for the `",
                    stringify!($reg),
                    "` register bitfield layout."
                )]
                $(#[$reg_attr])*
                pub struct Register;
                impl tock_registers::RegisterLongName for Register {}

                use tock_registers::fields::Field;

                $(
                    $crate::documented_bitfields!(
                        @field_pascal $valtype, $reg,
                        $(#[$field_attr])*
                        $field, $offset, $numbits, $values
                    );
                )*

                tock_registers::register_bitmasks!(
                    @debug $valtype, $reg, Register, [$($field),*]
                );
            }
        )*
    };
    {
        $valtype:ident,
        $(
            $(#[$reg_attr:meta])*
            $vis:vis $reg:ident [
                $(
                    $(#[$field_attr:meta])*
                    $field:ident OFFSET($offset:expr) NUMBITS($numbits:expr) $values:tt,
                )*
            ]
        ),* $(,)?
    } => {
        $(
            #[expect(
                non_snake_case,
                reason = "matches the GIC architectural register name"
            )]
            $(#[$reg_attr])*
            $vis mod $reg {
                #[derive(Clone, Copy)]
                #[doc = concat!(
                    "Register-long-name marker for the `",
                    stringify!($reg),
                    "` register bitfield layout."
                )]
                $(#[$reg_attr])*
                pub struct Register;
                impl tock_registers::RegisterLongName for Register {}

                use tock_registers::fields::Field;

                $(
                    $crate::documented_bitfields!(
                        @field $valtype, $reg,
                        $(#[$field_attr])*
                        $field, $offset, $numbits, $values
                    );
                )*

                tock_registers::register_bitmasks!(
                    @debug $valtype, $reg, Register, [$($field),*]
                );
            }
        )*
    };
    (
        @field $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        $field:ident, $offset:expr, $numbits:expr, $values:tt
    ) => {
        $(#[$field_attr])*
        pub const $field: Field<$valtype, Register> =
            Field::<$valtype, Register>::new(tock_registers::bitmask!($numbits), $offset);

        $crate::documented_bitfields!(
            @field_items $valtype, $reg,
            $(#[$field_attr])*
            $field, $offset, $numbits, $values
        );
    };
    // PTA and HCC already use SCREAMING_SNAKE_CASE, so expecting
    // `non_upper_case_globals` on them would be unfulfilled.
    (
        @field_pascal $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        PTA, $offset:expr, $numbits:expr, $values:tt
    ) => {
        $(#[$field_attr])*
        pub const PTA: Field<$valtype, Register> =
            Field::<$valtype, Register>::new(tock_registers::bitmask!($numbits), $offset);

        $crate::documented_bitfields!(
            @field_items $valtype, $reg,
            $(#[$field_attr])*
            PTA, $offset, $numbits, $values
        );
    };
    (
        @field_pascal $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        HCC, $offset:expr, $numbits:expr, $values:tt
    ) => {
        $(#[$field_attr])*
        pub const HCC: Field<$valtype, Register> =
            Field::<$valtype, Register>::new(tock_registers::bitmask!($numbits), $offset);

        $crate::documented_bitfields!(
            @field_items $valtype, $reg,
            $(#[$field_attr])*
            HCC, $offset, $numbits, $values
        );
    };
    (
        @field_pascal $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        $field:ident, $offset:expr, $numbits:expr, $values:tt
    ) => {
        #[expect(
            non_upper_case_globals,
            reason = "matches the GIC architectural field name"
        )]
        $(#[$field_attr])*
        pub const $field: Field<$valtype, Register> =
            Field::<$valtype, Register>::new(tock_registers::bitmask!($numbits), $offset);

        $crate::documented_bitfields!(
            @field_items $valtype, $reg,
            $(#[$field_attr])*
            $field, $offset, $numbits, $values
        );
    };
    (
        @field_items $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        $field:ident, $offset:expr, $numbits:expr,
        []
    ) => {
        #[expect(
            non_snake_case,
            reason = "matches the GIC architectural field name"
        )]
        $(#[$field_attr])*
        pub mod $field {
            use tock_registers::fields::{FieldValue, TryFromValue};
            use super::Register;

            $crate::documented_bitfields!(
                @set_clear $valtype, $reg,
                $(#[$field_attr])*
                $field, $offset, $numbits
            );

            #[derive(Debug)]
            #[doc = concat!(
                "Encoded values for the `",
                stringify!($field),
                "` field of `",
                stringify!($reg),
                "`; this field has no named values."
            )]
            $(#[$field_attr])*
            pub enum Value {}

            impl TryFromValue<$valtype> for Value {
                type EnumType = Value;

                fn try_from_value(_v: $valtype) -> Option<Self::EnumType> {
                    Option::None
                }
            }
        }
    };
    (
        @field_items $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        $field:ident, $offset:expr, $numbits:expr,
        [$( $(#[$val_attr:meta])* $valname:ident = $value:expr ),+ $(,)?]
    ) => {
        #[expect(
            non_snake_case,
            reason = "matches the GIC architectural field name"
        )]
        $(#[$field_attr])*
        pub mod $field {
            use tock_registers::fields::{FieldValue, TryFromValue};
            use super::Register;

            $(
                #[expect(
                    non_upper_case_globals,
                    reason = "matches the GIC architectural value name"
                )]
                $(#[$val_attr])*
                pub const $valname: FieldValue<$valtype, Register> =
                    FieldValue::<$valtype, Register>::new(
                        tock_registers::bitmask!($numbits),
                        $offset,
                        $value,
                    );
            )*

            $crate::documented_bitfields!(
                @set_clear $valtype, $reg,
                $(#[$field_attr])*
                $field, $offset, $numbits
            );

            #[derive(Copy, Clone, Debug, Eq, PartialEq)]
            #[repr($valtype)]
            #[doc = concat!(
                "Encoded values for the `",
                stringify!($field),
                "` field of `",
                stringify!($reg),
                "`."
            )]
            $(#[$field_attr])*
            pub enum Value {
                $(
                    $(#[$val_attr])*
                    $valname = $value,
                )*
            }

            impl TryFromValue<$valtype> for Value {
                type EnumType = Value;

                fn try_from_value(v: $valtype) -> Option<Self::EnumType> {
                    match v {
                        $(
                            x if x == Value::$valname as $valtype => Some(Value::$valname),
                        )*
                        _ => Option::None
                    }
                }
            }

            impl From<Value> for FieldValue<$valtype, Register> {
                fn from(v: Value) -> Self {
                    Self::new(
                        tock_registers::bitmask!($numbits),
                        $offset,
                        v as $valtype,
                    )
                }
            }
        }
    };
    (
        @set_clear $valtype:ident, $reg:ident,
        $(#[$field_attr:meta])*
        $field:ident,
        $offset:expr, $numbits:expr
    ) => {
        #[doc = concat!(
            "Field value that sets every bit of `",
            stringify!($field),
            "` in `",
            stringify!($reg),
            "`."
        )]
        $(#[$field_attr])*
        pub const SET: FieldValue<$valtype, Register> =
            FieldValue::<$valtype, Register>::new(
                tock_registers::bitmask!($numbits),
                $offset,
                tock_registers::bitmask!($numbits),
            );

        #[doc = concat!(
            "Field value that clears every bit of `",
            stringify!($field),
            "` in `",
            stringify!($reg),
            "`."
        )]
        $(#[$field_attr])*
        pub const CLEAR: FieldValue<$valtype, Register> =
            FieldValue::<$valtype, Register>::new(
                tock_registers::bitmask!($numbits),
                $offset,
                0,
            );

        const _: () = {
            assert!(
                SET.value == SET.mask(),
                "SET must set every bit in the field mask"
            );
            assert!(
                CLEAR.value == 0,
                "CLEAR must leave every field bit clear"
            );
            assert!(
                SET.mask() == CLEAR.mask(),
                "SET and CLEAR must use the same field mask"
            );
        };
    };
}

pub(crate) use documented_bitfields;
