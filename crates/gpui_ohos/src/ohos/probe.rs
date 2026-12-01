//! 采样与打点共用的那一份：微秒换算、分位、最大值，以及装样本的窗口。

use std::time::Duration;

/// 一秒最多几百条样本，存下全部分位比维护直方图简单，也不会因为桶宽把 8ms 与 66ms
/// 分到同一格里。
const MAX_SAMPLES: usize = 4096;

/// 换算成微秒，超出 `i32` 的部分截断。
pub(crate) fn micros(duration: Duration) -> i32 {
    let value = duration.as_micros();
    if value > i32::MAX as u128 {
        i32::MAX
    } else {
        value as i32
    }
}

/// 纳秒换算成微秒，超出 `i32` 的部分截断。
pub(crate) fn micros_from_nanos(nanos: i64) -> i32 {
    let value = nanos / 1_000;
    if value > i32::MAX as i64 {
        i32::MAX
    } else {
        value as i32
    }
}

/// 第 `percent` 分位。样本为空给 0。
pub(crate) fn percentile(values: &[i32], percent: usize) -> i32 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)]
}

/// 最大值。耗时不可能为负，样本为空给 0。
pub(crate) fn maximum(values: &[i32]) -> i32 {
    values.iter().fold(0, |highest, &value| highest.max(value))
}

/// 一组微秒样本。
#[derive(Default)]
pub(crate) struct Samples {
    values: Vec<i32>,
}

impl Samples {
    pub(crate) fn push(&mut self, duration: Duration) {
        self.push_micros(micros(duration));
    }

    pub(crate) fn push_micros(&mut self, micros: i32) {
        if self.values.len() < MAX_SAMPLES {
            self.values.push(micros);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub(crate) fn percentile(&self, percent: usize) -> i32 {
        percentile(&self.values, percent)
    }

    pub(crate) fn maximum(&self) -> i32 {
        maximum(&self.values)
    }
}
