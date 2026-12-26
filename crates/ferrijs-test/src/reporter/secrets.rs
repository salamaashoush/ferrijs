//! Keeps the values a run was told are secret out of everything reported.

use std::borrow::Cow;
use std::sync::Arc;

use crate::redact::Redactor;

use super::ReporterEvent;
use crate::model::{Attachment, AttachmentBody, TestAnnotation, TestFailure, TestOutcome, TestStep};

/// `event` without the secrets `redactor` knows.
#[must_use]
pub fn without_secrets<'e>(event: &'e ReporterEvent, redactor: &Redactor) -> Cow<'e, ReporterEvent> {
  if redactor.is_empty() {
    return Cow::Borrowed(event);
  }
  let pass = Pass(redactor);
  Cow::Owned(match event {
    ReporterEvent::TestOutput(output) => {
      let mut output = (**output).clone();
      pass.text(&mut output.text);
      ReporterEvent::TestOutput(Arc::new(output))
    },
    ReporterEvent::StepStarted(step) => {
      let mut step = (**step).clone();
      pass.text(&mut step.title);
      pass.maybe(&mut step.subtitle);
      pass.json(&mut step.params);
      ReporterEvent::StepStarted(Arc::new(step))
    },
    ReporterEvent::StepFinished(step) => {
      let mut step = (**step).clone();
      pass.text(&mut step.title);
      pass.maybe(&mut step.error);
      pass.json(&mut step.metadata);
      pass.annotations(&mut step.annotations);
      ReporterEvent::StepFinished(Arc::new(step))
    },
    ReporterEvent::TestFinished { outcome } => {
      let mut outcome = (**outcome).clone();
      pass.outcome(&mut outcome);
      ReporterEvent::TestFinished {
        outcome: Arc::new(outcome),
      }
    },
    ReporterEvent::RunError { error, worker_info } => {
      let mut error = error.clone();
      pass.failure(&mut error);
      ReporterEvent::RunError {
        error,
        worker_info: worker_info.clone(),
      }
    },
    ReporterEvent::RunHookFinished(hook) => {
      let mut hook = (**hook).clone();
      pass.maybe(&mut hook.error);
      pass.attachments(&mut hook.attachments);
      ReporterEvent::RunHookFinished(Arc::new(hook))
    },
    ReporterEvent::RunStarted { .. }
    | ReporterEvent::WorkerStarted { .. }
    | ReporterEvent::TestStarted { .. }
    | ReporterEvent::WorkerFinished { .. }
    | ReporterEvent::RunFinished { .. } => return Cow::Borrowed(event),
  })
}

struct Pass<'r>(&'r Redactor);

impl Pass<'_> {
  fn text(&self, text: &mut String) {
    if let Cow::Owned(clean) = self.0.redact(text) {
      *text = clean;
    }
  }

  fn maybe(&self, text: &mut Option<String>) {
    if let Some(text) = text {
      self.text(text);
    }
  }

  fn json(&self, value: &mut Option<serde_json::Value>) {
    if let Some(value) = value {
      self.0.redact_json(value);
    }
  }

  fn failure(&self, failure: &mut TestFailure) {
    self.text(&mut failure.message);
    self.maybe(&mut failure.stack);
    self.maybe(&mut failure.diff);
    self.maybe(&mut failure.snippet);
    self.maybe(&mut failure.error_context);
  }

  fn annotations(&self, annotations: &mut [TestAnnotation]) {
    for annotation in annotations {
      match annotation {
        TestAnnotation::Skip { reason, .. }
        | TestAnnotation::Slow { reason, .. }
        | TestAnnotation::Fixme { reason, .. }
        | TestAnnotation::Fail { reason, .. } => self.maybe(reason),
        TestAnnotation::Info { description, .. } => self.text(description),
        TestAnnotation::Only | TestAnnotation::Tag(_) | TestAnnotation::Lock(_) => {},
      }
    }
  }

  fn attachments(&self, attachments: &mut [Attachment]) {
    for attachment in attachments {
      if let AttachmentBody::Bytes(bytes) = &mut attachment.body
        && let Ok(text) = std::str::from_utf8(bytes)
        && let Cow::Owned(clean) = self.0.redact(text)
      {
        *bytes = clean.into_bytes();
      }
    }
  }

  fn steps(&self, steps: &mut [TestStep]) {
    for step in steps {
      self.text(&mut step.title);
      self.maybe(&mut step.subtitle);
      let mut params = step.params.as_ref().map(crate::step::StepParams::to_value);
      self.json(&mut params);
      step.params = params.map(Into::into);
      self.maybe(&mut step.error);
      self.json(&mut step.metadata);
      self.annotations(&mut step.annotations);
      self.steps(&mut step.steps);
    }
  }

  fn outcome(&self, outcome: &mut TestOutcome) {
    for failure in outcome.error.iter_mut().chain(&mut outcome.errors) {
      self.failure(failure);
    }
    self.text(&mut outcome.stdout);
    self.text(&mut outcome.stderr);
    self.annotations(&mut outcome.annotations);
    self.attachments(&mut outcome.attachments);
    self.steps(&mut outcome.steps);
  }
}
