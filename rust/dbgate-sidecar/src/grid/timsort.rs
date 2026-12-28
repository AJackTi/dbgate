//! Port of Array.prototype.sort from V8 (third_party/v8/builtins/array-sort.tq). Order of rows is the same as in JS also
//! when the compare function is not consistent, which happens for each column with both texts and nulls.

use std::cmp::Ordering;

const MIN_GALLOP_WINS: usize = 7;

struct Sorter<'a, T, F> {
    work: &'a mut [T],
    /// Returns true when the first item is before the second one
    is_less: F,
    min_gallop: usize,
    /// Start and length
    runs: Vec<(usize, usize)>,
}

pub fn sort_by<T: Copy>(work: &mut [T], compare: impl Fn(T, T) -> Ordering) {
    if work.len() < 2 {
        return;
    }
    let mut remaining = work.len();
    let mut low = 0;
    let mut min_run = remaining;
    let mut lost_bit = 0;
    while min_run >= 64 {
        lost_bit |= min_run & 1;
        min_run >>= 1;
    }
    min_run += lost_bit;
    let mut sorter = Sorter {
        work,
        is_less: |a, b| compare(a, b).is_lt(),
        min_gallop: MIN_GALLOP_WINS,
        runs: vec![],
    };
    while remaining > 0 {
        let mut length = sorter.make_run(low, low + remaining);
        if length < min_run {
            let forced = min_run.min(remaining);
            sorter.insertion_sort(low, low + length, low + forced);
            length = forced;
        }
        sorter.runs.push((low, length));
        sorter.merge_collapse();
        low += length;
        remaining -= length;
    }
    while sorter.runs.len() > 1 {
        let mut n = sorter.runs.len() - 2;
        if n > 0 && sorter.runs[n - 1].1 < sorter.runs[n + 1].1 {
            n -= 1;
        }
        sorter.merge_at(n);
    }
}

/// Finds position of an item. `is_right` accepts items after the position. The search starts at `hint`.
fn gallop<T: Copy>(array: &[T], hint: usize, is_right: impl Fn(T) -> bool) -> usize {
    let length = array.len();
    let mut last = 0;
    let mut offset = 1;
    let (mut from, mut to);
    if is_right(array[hint]) {
        let max = hint + 1;
        while offset < max && is_right(array[hint - offset]) {
            last = offset;
            offset = (offset << 1) + 1;
        }
        // without decrement of `last` in the original, it is incremented later
        from = hint + 1 - offset.min(max);
        to = hint - last;
    } else {
        let max = length - hint;
        while offset < max && !is_right(array[hint + offset]) {
            last = offset;
            offset = (offset << 1) + 1;
        }
        from = last + hint + 1;
        to = offset.min(max) + hint;
    }
    while from < to {
        let middle = from + ((to - from) >> 1);
        if is_right(array[middle]) {
            to = middle;
        } else {
            from = middle + 1;
        }
    }
    to
}

impl<T: Copy, F: Fn(T, T) -> bool> Sorter<'_, T, F> {
    fn insertion_sort(&mut self, low: usize, start: usize, high: usize) {
        for start in start.max(low + 1)..high {
            let pivot = self.work[start];
            let (mut left, mut right) = (low, start);
            while left < right {
                let middle = left + ((right - left) >> 1);
                if (self.is_less)(pivot, self.work[middle]) {
                    right = middle;
                } else {
                    left = middle + 1;
                }
            }
            self.work.copy_within(left..start, left + 1);
            self.work[left] = pivot;
        }
    }

    fn make_run(&mut self, low: usize, high: usize) -> usize {
        if low + 1 == high {
            return 1;
        }
        let is_next_less = |x: usize| (self.is_less)(self.work[x], self.work[x - 1]);
        let is_descending = is_next_less(low + 1);
        let mut end = low + 2;
        while end < high && is_next_less(end) == is_descending {
            end += 1;
        }
        if is_descending {
            self.work[low..end].reverse();
        }
        end - low
    }

    /// Position after all items which are not greater than the key
    fn gallop_right(&self, array: &[T], key: T, hint: usize) -> usize {
        gallop(array, hint, |x| (self.is_less)(key, x))
    }

    /// Position before all items which are not less than the key
    fn gallop_left(&self, array: &[T], key: T, hint: usize) -> usize {
        gallop(array, hint, |x| !(self.is_less)(x, key))
    }

    fn is_invariant_established(&self, n: usize) -> bool {
        n < 2 || self.runs[n - 2].1 > self.runs[n - 1].1 + self.runs[n].1
    }

    fn merge_collapse(&mut self) {
        while self.runs.len() > 1 {
            let mut n = self.runs.len() - 2;
            if !self.is_invariant_established(n + 1) || !self.is_invariant_established(n) {
                if self.runs[n - 1].1 < self.runs[n + 1].1 {
                    n -= 1;
                }
            } else if self.runs[n].1 > self.runs[n + 1].1 {
                break;
            }
            self.merge_at(n);
        }
    }

    fn merge_at(&mut self, index: usize) {
        let (mut base_a, mut length_a) = self.runs[index];
        let (base_b, mut length_b) = self.runs[index + 1];
        self.runs[index].1 = length_a + length_b;
        self.runs.remove(index + 1);

        let run_a = &self.work[base_a..base_b];
        let skipped = self.gallop_right(run_a, self.work[base_b], 0);
        base_a += skipped;
        length_a -= skipped;
        if length_a == 0 {
            return;
        }
        let run_b = &self.work[base_b..base_b + length_b];
        length_b = self.gallop_left(run_b, self.work[base_b - 1], length_b - 1);
        if length_b == 0 {
            return;
        }
        if length_a <= length_b {
            self.merge_low(base_a, length_a, base_b, length_b);
        } else {
            self.merge_high(base_a, length_a, base_b, length_b);
        }
    }

    fn merge_low(
        &mut self,
        base_a: usize,
        mut length_a: usize,
        base_b: usize,
        mut length_b: usize,
    ) {
        let temp = self.work[base_a..base_a + length_a].to_vec();
        let mut dest = base_a;
        let mut cursor_temp = 0;
        let mut cursor_b = base_b;

        self.work[dest] = self.work[cursor_b];
        dest += 1;
        cursor_b += 1;
        length_b -= 1;

        let mut min_gallop = self.min_gallop;
        // Finished when all items of B are used, or when only the last item of A remains
        'merge: while length_b > 0 && length_a > 1 {
            let (mut wins_a, mut wins_b) = (0, 0);
            loop {
                if (self.is_less)(self.work[cursor_b], temp[cursor_temp]) {
                    self.work[dest] = self.work[cursor_b];
                    dest += 1;
                    cursor_b += 1;
                    wins_b += 1;
                    length_b -= 1;
                    wins_a = 0;
                    if length_b == 0 {
                        break 'merge;
                    }
                    if wins_b >= min_gallop {
                        break;
                    }
                } else {
                    self.work[dest] = temp[cursor_temp];
                    dest += 1;
                    cursor_temp += 1;
                    wins_a += 1;
                    length_a -= 1;
                    wins_b = 0;
                    if length_a == 1 {
                        break 'merge;
                    }
                    if wins_a >= min_gallop {
                        break;
                    }
                }
            }
            min_gallop += 1;
            let mut is_first = true;
            while wins_a >= MIN_GALLOP_WINS || wins_b >= MIN_GALLOP_WINS || is_first {
                is_first = false;
                min_gallop = (min_gallop - 1).max(1);
                self.min_gallop = min_gallop;

                let rest = &temp[cursor_temp..cursor_temp + length_a];
                wins_a = self.gallop_right(rest, self.work[cursor_b], 0);
                if wins_a > 0 {
                    self.work[dest..dest + wins_a].copy_from_slice(&rest[..wins_a]);
                    dest += wins_a;
                    cursor_temp += wins_a;
                    length_a -= wins_a;
                    // zero is possible only when the compare function is not consistent
                    if length_a <= 1 {
                        break 'merge;
                    }
                }
                self.work[dest] = self.work[cursor_b];
                dest += 1;
                cursor_b += 1;
                length_b -= 1;
                if length_b == 0 {
                    break 'merge;
                }

                let rest = &self.work[cursor_b..cursor_b + length_b];
                wins_b = self.gallop_left(rest, temp[cursor_temp], 0);
                if wins_b > 0 {
                    self.work.copy_within(cursor_b..cursor_b + wins_b, dest);
                    dest += wins_b;
                    cursor_b += wins_b;
                    length_b -= wins_b;
                    if length_b == 0 {
                        break 'merge;
                    }
                }
                self.work[dest] = temp[cursor_temp];
                dest += 1;
                cursor_temp += 1;
                length_a -= 1;
                if length_a == 1 {
                    break 'merge;
                }
            }
            min_gallop += 1;
            self.min_gallop = min_gallop;
        }
        if length_a == 1 {
            self.work.copy_within(cursor_b..cursor_b + length_b, dest);
            dest += length_b;
        }
        self.work[dest..dest + length_a]
            .copy_from_slice(&temp[cursor_temp..cursor_temp + length_a]);
    }

    /// The same as `merge_low`, but from the end. `end_*` are positions after the last unused items.
    fn merge_high(
        &mut self,
        base_a: usize,
        mut length_a: usize,
        base_b: usize,
        mut length_b: usize,
    ) {
        let temp = self.work[base_b..base_b + length_b].to_vec();
        let mut dest = base_b + length_b;
        let mut end_a = base_a + length_a;

        dest -= 1;
        end_a -= 1;
        length_a -= 1;
        self.work[dest] = self.work[end_a];

        let mut min_gallop = self.min_gallop;
        // all unused items of B are temp[..length_b]
        'merge: while length_a > 0 && length_b > 1 {
            let (mut wins_a, mut wins_b) = (0, 0);
            loop {
                dest -= 1;
                if (self.is_less)(temp[length_b - 1], self.work[end_a - 1]) {
                    end_a -= 1;
                    self.work[dest] = self.work[end_a];
                    wins_a += 1;
                    length_a -= 1;
                    wins_b = 0;
                    if length_a == 0 {
                        break 'merge;
                    }
                    if wins_a >= min_gallop {
                        break;
                    }
                } else {
                    length_b -= 1;
                    self.work[dest] = temp[length_b];
                    wins_b += 1;
                    wins_a = 0;
                    if length_b == 1 {
                        break 'merge;
                    }
                    if wins_b >= min_gallop {
                        break;
                    }
                }
            }
            min_gallop += 1;
            let mut is_first = true;
            while wins_a >= MIN_GALLOP_WINS || wins_b >= MIN_GALLOP_WINS || is_first {
                is_first = false;
                min_gallop = (min_gallop - 1).max(1);
                self.min_gallop = min_gallop;

                let rest = &self.work[base_a..base_a + length_a];
                wins_a = length_a - self.gallop_right(rest, temp[length_b - 1], length_a - 1);
                if wins_a > 0 {
                    dest -= wins_a;
                    self.work.copy_within(end_a - wins_a..end_a, dest);
                    end_a -= wins_a;
                    length_a -= wins_a;
                    if length_a == 0 {
                        break 'merge;
                    }
                }
                dest -= 1;
                length_b -= 1;
                self.work[dest] = temp[length_b];
                if length_b == 1 {
                    break 'merge;
                }

                let rest = &temp[..length_b];
                wins_b = length_b - self.gallop_left(rest, self.work[end_a - 1], length_b - 1);
                if wins_b > 0 {
                    dest -= wins_b;
                    self.work[dest..dest + wins_b].copy_from_slice(&rest[length_b - wins_b..]);
                    length_b -= wins_b;
                    if length_b <= 1 {
                        break 'merge;
                    }
                }
                dest -= 1;
                end_a -= 1;
                self.work[dest] = self.work[end_a];
                length_a -= 1;
                if length_a == 0 {
                    break 'merge;
                }
            }
            min_gallop += 1;
            self.min_gallop = min_gallop;
        }
        if length_b == 1 {
            dest -= length_a;
            self.work.copy_within(end_a - length_a..end_a, dest);
        }
        self.work[dest - length_b..dest].copy_from_slice(&temp[..length_b]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_stable_sort() {
        let mut seed = 1u32;
        let mut random = |max: u32| {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            (seed >> 16) % max
        };
        for length in [0, 1, 2, 3, 31, 64, 65, 500, 5000] {
            for max in [1, 2, 50, 30000] {
                let mut items: Vec<(u32, u32)> = (0..length).map(|x| (random(max), x)).collect();
                // parts which are already sorted
                items[..length as usize / 3].sort();
                items[length as usize / 2..].sort_by(|a, b| b.cmp(a));
                let mut expected = items.clone();
                expected.sort_by_key(|x| x.0);
                sort_by(&mut items, |a, b| a.0.cmp(&b.0));
                assert_eq!(items, expected);
            }
        }
    }
}
