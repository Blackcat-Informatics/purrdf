// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{Capture, Chain, EndEvent, EndOutput, StorageFinding};

impl<'a> EndOutput<'a> {
    pub(in crate::v2::forward) fn new(deliver: &'a mut dyn FnMut(EndEvent)) -> Self {
        Self::at_point(true, deliver)
    }

    pub(super) fn at_point(end: bool, deliver: &'a mut dyn FnMut(EndEvent)) -> Self {
        Self {
            deliver,
            project_storage: true,
            selection: Capture::None,
            end,
            declared: false,
            spent: None,
            work_from: None,
        }
    }

    pub(in crate::v2::forward) const fn capture_selection(&mut self, capture: Capture) {
        self.selection = capture;
    }

    pub(super) fn nested(&mut self, project_storage: bool) -> EndOutput<'_> {
        EndOutput {
            deliver: self.deliver,
            project_storage: self.project_storage && project_storage,
            selection: self.selection,
            end: self.end,
            declared: self.declared,
            spent: None,
            work_from: None,
        }
    }

    pub(super) fn storage(&mut self, finding: StorageFinding) {
        if self.project_storage {
            (self.deliver)(EndEvent::Storage(finding));
        }
    }

    pub(super) fn uncommitted_tail(&mut self, segment: u64, chain: &Chain) {
        if let Some(tail) = chain.tail() {
            (self.deliver)(EndEvent::UncommittedTail(segment, tail));
        }
    }
}
