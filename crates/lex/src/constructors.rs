// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The inherent constructors whose whole body is one conversion.
//!
//! Every PurRDF type that carries a caller's text — an error's message, a
//! term's lexical form, a label — takes it the same way: as
//! `impl Into<String>`, so a `&str`, a `String` and a `format!` all work and
//! at most one allocation is made, converted once more into whatever the
//! field stores (`String`, `Arc<str>`, `Box<str>`). (A type's empty value is not one of these: it
//! is `#[derive(Default)]`, or a `new` that `purrdf_hash::default_from_new!`
//! answers `Default` from.)
//!
//! These bodies are the same code whatever type they build, so they are
//! written once, here, as [`constructors!`](macro@crate::constructors), and
//! every type instantiates them. `thin_rust_error::variant_from!` supplies the
//! `From` impls that wrap a lower layer's error in one variant.
//! One spelling keeps the signature uniform across the workspace (no
//! constructor takes `&str` where its neighbour takes `String`) and leaves no
//! second body to drift.

/// Implement resident `Clone` through a type's original admitted clone body.
/// Native callers use `clone_with_memory` directly and retain its admission.
#[macro_export]
macro_rules! resident_clone {
    ($type:ty) => {
        impl Clone for $type {
            fn clone(&self) -> Self {
                let mut resident = $crate::allocation::Resident;
                self.clone_with_memory(&mut $crate::allocation::Memory::new(&mut resident))
                    .expect("resident diagnostic clone allocation")
            }
        }
    };
}

/// Inherent constructors whose whole body is one conversion.
///
/// The macro takes one `impl` header (lifetime parameters allowed) and a list
/// of constructor declarations, each a signature with its body replaced by the
/// shape it builds. Attributes (documentation, `#[must_use]`, `#[inline]`) and
/// visibility are copied onto the generated function. An untyped text parameter
/// accepts `impl Into<String>`, converted once more into the field's own type.
/// A declared source type moves its original value directly through `Into`,
/// including an already admitted immutable text owner.
///
/// | Declaration | Generated body |
/// |---|---|
/// | `fn name(text) -> Self::Variant;` | `Self::Variant(text.into())` |
/// | `fn name(text, at: usize) -> Self::Variant { .. };` | `Self::Variant { text: text.into(), at }` |
/// | `fn name(text) -> Self;` | `Self(text.into())` |
/// | `fn name(text) -> Self { .. };` | `Self { text: text.into() }` |
/// | `fn name(text) -> Self { cause: None };` | `Self { text: text.into(), cause: None }` |
/// | `fn name(text: Source) -> Self { .. };` | `Self { text: text.into() }` |
///
/// In the brace forms the text parameter's name is its field's name, and every
/// further `name: Type` parameter is moved into the field of the same name.
///
/// ```rust
/// use std::sync::Arc;
///
/// #[derive(Debug, PartialEq, Eq)]
/// enum Refusal {
///     Config(String),
///     Syntax { reason: String, at: usize },
/// }
///
/// purrdf_lex::constructors! {
///     impl Refusal {
///         /// A configuration refusal.
///         pub fn config(what) -> Self::Config;
///         /// A syntax refusal at a byte offset.
///         pub fn syntax(reason, at: usize) -> Self::Syntax { .. };
///     }
/// }
///
/// #[derive(Debug, PartialEq, Eq)]
/// struct Label {
///     text: Arc<str>,
/// }
///
/// purrdf_lex::constructors! {
///     impl Label {
///         /// Wrap a label.
///         pub fn new(text) -> Self { .. };
///     }
/// }
///
/// assert_eq!(Refusal::config("no base"), Refusal::Config("no base".to_owned()));
/// assert_eq!(
///     Refusal::syntax(format!("unexpected {}", '}'), 7),
///     Refusal::Syntax { reason: "unexpected }".to_owned(), at: 7 },
/// );
/// assert_eq!(&*Label::new("a").text, "a");
/// ```
#[macro_export]
macro_rules! constructors {
    (impl <$($lifetime:lifetime),+> $type:ty { $($items:tt)* }) => {
        impl <$($lifetime),+> $type {
            $crate::constructors!(@items $($items)*);
        }
    };
    (impl $type:ty { $($items:tt)* }) => {
        impl $type {
            $crate::constructors!(@items $($items)*);
        }
    };
    (@items) => {};
    (@items $(#[$meta:meta])* $visibility:vis fn $name:ident($field:ident: $source:ty) -> Self; $($rest:tt)*) => {
        $(#[$meta])*
        $visibility fn $name($field: $source) -> Self {
            Self($field.into())
        }
        $crate::constructors!(@items $($rest)*);
    };
    (@items $(#[$meta:meta])* $visibility:vis fn $name:ident($field:ident: $source:ty) -> Self { .. }; $($rest:tt)*) => {
        $(#[$meta])*
        $visibility fn $name($field: $source) -> Self {
            Self { $field: $field.into() }
        }
        $crate::constructors!(@items $($rest)*);
    };
    (@items
        $(#[$meta:meta])* $vis:vis fn $name:ident($text:ident) -> Self;
        $($rest:tt)*
    ) => {
        $(#[$meta])*
        $vis fn $name($text: impl ::core::convert::Into<::std::string::String>) -> Self {
            Self($crate::__text_field!($text))
        }
        $crate::constructors!(@items $($rest)*);
    };
    (@items
        $(#[$meta:meta])* $vis:vis fn $name:ident($text:ident) -> Self { .. };
        $($rest:tt)*
    ) => {
        $(#[$meta])*
        $vis fn $name($text: impl ::core::convert::Into<::std::string::String>) -> Self {
            Self { $text: $crate::__text_field!($text) }
        }
        $crate::constructors!(@items $($rest)*);
    };
    (@items
        $(#[$meta:meta])* $vis:vis fn $name:ident($text:ident) -> Self::$variant:ident;
        $($rest:tt)*
    ) => {
        $(#[$meta])*
        $vis fn $name($text: impl ::core::convert::Into<::std::string::String>) -> Self {
            Self::$variant($crate::__text_field!($text))
        }
        $crate::constructors!(@items $($rest)*);
    };
    (@items
        $(#[$meta:meta])* $vis:vis fn $name:ident($text:ident) -> Self {
            $($field:ident: $value:expr),+ $(,)?
        };
        $($rest:tt)*
    ) => {
        $(#[$meta])*
        $vis fn $name($text: impl ::core::convert::Into<::std::string::String>) -> Self {
            Self {
                $text: $crate::__text_field!($text),
                $($field: $value),+
            }
        }
        $crate::constructors!(@items $($rest)*);
    };
    (@items
        $(#[$meta:meta])* $vis:vis fn $name:ident($text:ident $(, $field:ident: $field_type:ty)* $(,)?)
            -> Self::$variant:ident { .. };
        $($rest:tt)*
    ) => {
        $(#[$meta])*
        $vis fn $name(
            $text: impl ::core::convert::Into<::std::string::String>,
            $($field: $field_type),*
        ) -> Self {
            Self::$variant {
                $text: $crate::__text_field!($text),
                $($field),*
            }
        }
        $crate::constructors!(@items $($rest)*);
    };
}

/// The one conversion [`constructors!`](crate::constructors) applies to a text
/// parameter: into `String`, then into the field's own type.
#[doc(hidden)]
#[macro_export]
macro_rules! __text_field {
    ($text:ident) => {
        ::core::convert::Into::into(::core::convert::Into::<::std::string::String>::into($text))
    };
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[derive(Debug, PartialEq, Eq)]
    enum Refusal {
        Config(String),
        Shared(Arc<str>),
        Syntax {
            reason: String,
            at: usize,
        },
        Located {
            reason: Box<str>,
            line: u32,
            column: u32,
        },
    }

    crate::constructors! {
        impl Refusal {
            fn config(what) -> Self::Config;
            fn shared(what) -> Self::Shared;
            fn syntax(reason, at: usize) -> Self::Syntax { .. };
            fn located(reason, line: u32, column: u32) -> Self::Located { .. };
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Tuple(String);

    #[derive(Debug, PartialEq, Eq)]
    struct Named {
        label: Arc<str>,
    }

    crate::constructors! {
        impl Tuple {
            fn new(text) -> Self;
        }
    }

    crate::constructors! {
        impl Named {
            fn new(label) -> Self { .. };
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Borrowing<'a> {
        Owned(String),
        Borrowed(&'a str),
    }

    crate::constructors! {
        impl<'a> Borrowing<'a> {
            fn owned(text) -> Self::Owned;
        }
    }

    #[test]
    fn a_tuple_variant_takes_any_text() {
        assert_eq!(Refusal::config("a"), Refusal::Config("a".to_owned()));
        assert_eq!(
            Refusal::config(String::from("b")),
            Refusal::Config("b".to_owned())
        );
        assert_eq!(
            Refusal::shared(format!("{}", 1)),
            Refusal::Shared("1".into())
        );
    }

    #[test]
    fn a_struct_variant_moves_its_other_fields() {
        assert_eq!(
            Refusal::syntax("bad", 3),
            Refusal::Syntax {
                reason: "bad".to_owned(),
                at: 3
            }
        );
        assert_eq!(
            Refusal::located("gone", 2, 9),
            Refusal::Located {
                reason: "gone".into(),
                line: 2,
                column: 9
            }
        );
    }

    #[test]
    fn newtypes_convert_into_their_field() {
        assert_eq!(Tuple::new("x"), Tuple("x".to_owned()));
        assert_eq!(&*Named::new("y").label, "y");
    }

    #[test]
    fn a_type_with_lifetime_parameters_takes_constructors() {
        assert_eq!(
            Borrowing::owned("seed"),
            Borrowing::Owned("seed".to_owned())
        );
        assert_ne!(Borrowing::owned("seed"), Borrowing::Borrowed("seed"));
    }
}
