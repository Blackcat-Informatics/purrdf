// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_gts::v2::snapshot::HttpRangeResponse;
use std::io;

pub(super) struct Reply<'a> {
    pub(super) status: u16,
    pub(super) fields: Vec<(&'static str, String)>,
    pub(super) body: Option<&'a [u8]>,
}
impl io::Read for Reply<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.body.as_mut().expect("unadmitted HTTP body").read(out)
    }
}
impl HttpRangeResponse for Reply<'_> {
    fn status(&self) -> u16 {
        self.status
    }
    fn headers(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.fields
            .iter()
            .map(|(k, v)| (k.as_bytes(), v.as_bytes()))
    }
}
