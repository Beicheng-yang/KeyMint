//! 灵键快速剪辑 P0：单轨时间轴模型、精确有理时钟、互动编辑事务与撤销重做。
//! 作者：yangyang
//!
//! 核心口径与 `../quick-clip-prototype/keymint-quick-clip.html` 对齐：
//! - 每段源区间为半开 `[src_in, src_out)`，输出区间同样半开；内部接点归右，末尾为 EOF。
//! - 倍率为 0.1–10 的有理数；输出时长 = 源时长 / 倍率，所有边界用任意宽无符号整数做
//!   最简有理数累计，避免千段异倍率时分母最小公倍数超过 i128 导致溢出，也不逐段舍入。
//! - VFR 源按源 PTS 定位帧；30/60 CFR 帧号与 48k 音频样本号一律按全片绝对时钟计算。
//! - 编辑通过 Snapshot 入栈，撤销栈最多 80 步；连续拖动由 `begin_edit`/`end_edit` 合并为一次历史。
//!
//! 独立编译测试：`rustc --edition=2021 --test src/tools/quick_clip/timeline.rs -o <临时目录>/timeline_test`

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{
    atomic::{AtomicU64, Ordering as AtomicOrdering},
    Arc,
};

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: test_alloc::CountingAllocator = test_alloc::CountingAllocator;

#[cfg(test)]
mod test_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicIsize, Ordering};

    pub static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
    pub static PEAK_BYTES: AtomicIsize = AtomicIsize::new(0);

    pub struct CountingAllocator;

    fn record(delta: isize) {
        let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
        PEAK_BYTES.fetch_max(live, Ordering::Relaxed);
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                record(layout.size() as isize);
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                record(layout.size() as isize);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            record(-(layout.size() as isize));
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                record(new_size as isize - layout.size() as isize);
            }
            new_ptr
        }
    }

    pub fn live_bytes() -> isize {
        LIVE_BYTES.load(Ordering::Relaxed)
    }

    pub fn peak_bytes() -> isize {
        PEAK_BYTES.load(Ordering::Relaxed)
    }

    pub fn reset_peak() {
        PEAK_BYTES.store(live_bytes(), Ordering::Relaxed);
    }
}

pub const HISTORY_LIMIT: usize = 80;
pub const MAX_MOSAICS: usize = 3;
pub const SAMPLE_RATE: u32 = 48_000;

const LIMB_BASE: u64 = 1_000_000_000;

// ── 错误 ────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TimelineError {
    InvalidRational,
    InvalidSource,
    InvalidSpeed,
    InvalidSegmentRange,
    UnknownSegment(SegmentId),
    NoSelection,
    PlayheadOutsideSelection,
    SplitMarginTooShort,
    TrimTooShort,
    InvalidRect,
    InvalidCrop,
    InvalidMosaic,
    MosaicLimitReached,
    InvalidReorder,
    EditInProgress,
    NoEditInProgress,
    Arithmetic,
    ClockOverflow,
}

impl fmt::Display for TimelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRational => write!(f, "有理数非法（分母必须为正且数值非负）"),
            Self::InvalidSource => write!(f, "源参数非法"),
            Self::InvalidSpeed => write!(f, "倍率必须在 0.1×–10× 之间"),
            Self::InvalidSegmentRange => write!(f, "源入出点非法"),
            Self::UnknownSegment(id) => write!(f, "片段 {} 不存在", id.0),
            Self::NoSelection => write!(f, "当前没有选中片段"),
            Self::PlayheadOutsideSelection => write!(f, "播放头不在所选片段内部"),
            Self::SplitMarginTooShort => write!(f, "分割两侧源时长必须严格大于 0.2s"),
            Self::TrimTooShort => write!(f, "裁剪后源时长至少 0.2s"),
            Self::InvalidRect => write!(f, "归一化矩形非法"),
            Self::InvalidCrop => write!(f, "裁剪区域非法"),
            Self::InvalidMosaic => write!(f, "马赛克区域非法"),
            Self::MosaicLimitReached => write!(f, "每段最多 3 处马赛克"),
            Self::InvalidReorder => write!(f, "排序目标非法"),
            Self::EditInProgress => write!(f, "已有编辑事务进行中"),
            Self::NoEditInProgress => write!(f, "没有进行中的编辑事务"),
            Self::Arithmetic => write!(f, "数值运算失败"),
            Self::ClockOverflow => write!(f, "帧号或样本号超出 u64 范围"),
        }
    }
}

impl std::error::Error for TimelineError {}

// ── 任意宽无符号整数与最简有理数 ────────────────────────────────────────────

#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
struct BigUint {
    // 小端 base 1e9，无高位零肢。
    limbs: Vec<u32>,
}

impl BigUint {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn from_u128(mut value: u128) -> Self {
        let mut limbs = Vec::new();
        while value > 0 {
            limbs.push((value % LIMB_BASE as u128) as u32);
            value /= LIMB_BASE as u128;
        }
        Self { limbs }
    }

    fn from_u64(value: u64) -> Self {
        Self::from_u128(value as u128)
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn add(&self, other: &Self) -> Self {
        let len = self.limbs.len().max(other.limbs.len());
        let mut limbs = Vec::with_capacity(len + 1);
        let mut carry = 0u64;
        for i in 0..len {
            let a = self.limbs.get(i).copied().unwrap_or(0) as u64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as u64;
            let sum = a + b + carry;
            limbs.push((sum % LIMB_BASE) as u32);
            carry = sum / LIMB_BASE;
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        Self { limbs }
    }

    fn sub(&self, other: &Self) -> Option<Self> {
        if self < other {
            return None;
        }
        let mut limbs = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0i64;
        for i in 0..self.limbs.len() {
            let a = self.limbs[i] as i64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as i64 + borrow;
            let mut diff = a - b;
            if diff < 0 {
                diff += LIMB_BASE as i64;
                borrow = 1;
            } else {
                borrow = 0;
            }
            limbs.push(diff as u32);
        }
        if borrow != 0 {
            return None;
        }
        let mut out = Self { limbs };
        out.normalize();
        Some(out)
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut limbs = vec![0u32; self.limbs.len() + other.limbs.len() + 1];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in other.limbs.iter().enumerate() {
                let cur = limbs[i + j] as u64 + a as u64 * b as u64 + carry;
                limbs[i + j] = (cur % LIMB_BASE) as u32;
                carry = cur / LIMB_BASE;
            }
            let mut k = i + other.limbs.len();
            while carry > 0 {
                let cur = limbs[k] as u64 + carry;
                limbs[k] = (cur % LIMB_BASE) as u32;
                carry = cur / LIMB_BASE;
                k += 1;
            }
        }
        let mut out = Self { limbs };
        out.normalize();
        out
    }

    fn mul_small(&self, factor: u32) -> Self {
        if factor == 0 || self.is_zero() {
            return Self::zero();
        }
        let mut limbs = Vec::with_capacity(self.limbs.len() + 1);
        let mut carry = 0u64;
        for &limb in &self.limbs {
            let cur = limb as u64 * factor as u64 + carry;
            limbs.push((cur % LIMB_BASE) as u32);
            carry = cur / LIMB_BASE;
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        Self { limbs }
    }

    fn div_rem_small(&self, divisor: u32) -> (Self, u32) {
        debug_assert!(divisor > 0);
        let mut quotient = vec![0u32; self.limbs.len()];
        let mut rem = 0u64;
        for i in (0..self.limbs.len()).rev() {
            let cur = rem * LIMB_BASE + self.limbs[i] as u64;
            quotient[i] = (cur / divisor as u64) as u32;
            rem = cur % divisor as u64;
        }
        let mut out = Self { limbs: quotient };
        out.normalize();
        (out, rem as u32)
    }

    fn to_f64_scaled(&self) -> (f64, i32) {
        if self.limbs.is_empty() {
            return (0.0, 0);
        }
        let top = self.limbs.len() - 1;
        let start = top.saturating_sub(2);
        let mut mantissa = 0.0f64;
        for i in (start..=top).rev() {
            mantissa = mantissa * 1_000_000_000.0 + self.limbs[i] as f64;
        }
        (mantissa, (start as i32) * 9)
    }

    fn ratio_approx(num: &Self, den: &Self) -> f64 {
        if num.is_zero() {
            return 0.0;
        }
        let (nm, ne) = num.to_f64_scaled();
        let (dm, de) = den.to_f64_scaled();
        let base = nm / dm;
        let exp = ne - de;
        if exp >= 0 {
            base * 10f64.powi(exp)
        } else {
            base / 10f64.powi(-exp)
        }
    }

    // 一般除法：逐肢长除，商位用近似值起步后至多校正一两次，避免 30 次二分。
    fn div_rem(&self, divisor: &Self) -> Option<(Self, Self)> {
        if divisor.is_zero() {
            return None;
        }
        if self < divisor {
            return Some((Self::zero(), self.clone()));
        }
        if self == divisor {
            return Some((Self::from_u64(1), Self::zero()));
        }
        if divisor.limbs.len() == 1 {
            let (q, r) = self.div_rem_small(divisor.limbs[0]);
            return Some((q, Self::from_u64(r as u64)));
        }
        let mut quotient = vec![0u32; self.limbs.len()];
        let mut rem = Self::zero();
        let max_digit = (LIMB_BASE - 1) as u32;
        for i in (0..self.limbs.len()).rev() {
            if rem.is_zero() {
                if self.limbs[i] != 0 {
                    rem = Self::from_u64(self.limbs[i] as u64);
                }
            } else {
                rem.limbs.insert(0, self.limbs[i]);
            }
            let estimate = Self::ratio_approx(&rem, divisor);
            let mut q = if estimate.is_finite() {
                estimate.floor().clamp(0.0, max_digit as f64) as u32
            } else {
                0
            };
            while q > 0 && divisor.mul_small(q) > rem {
                q -= 1;
            }
            while q < max_digit && divisor.mul_small(q + 1) <= rem {
                q += 1;
            }
            if q > 0 {
                let sub = divisor.mul_small(q);
                rem = rem.sub(&sub).expect("quotient digit must fit remainder");
            }
            quotient[i] = q;
        }
        let mut out_q = Self { limbs: quotient };
        out_q.normalize();
        Some((out_q, rem))
    }

    fn rem(&self, divisor: &Self) -> Self {
        if self < divisor {
            return self.clone();
        }
        if self == divisor {
            return Self::zero();
        }
        self.div_rem(divisor).expect("divisor is non-zero").1
    }

    fn gcd(mut a: Self, mut b: Self) -> Self {
        if a == b {
            return a;
        }
        if a.is_zero() {
            return b;
        }
        if b.is_zero() {
            return a;
        }
        while !b.is_zero() {
            let r = a.rem(&b);
            a = b;
            b = r;
        }
        a
    }

    fn to_u64_checked(&self) -> Option<u64> {
        let mut value = 0u64;
        for &limb in self.limbs.iter().rev() {
            value = value.checked_mul(LIMB_BASE)?;
            value = value.checked_add(limb as u64)?;
        }
        Some(value)
    }

    fn to_decimal(&self) -> String {
        if self.limbs.is_empty() {
            return "0".to_string();
        }
        let mut out = self.limbs[self.limbs.len() - 1].to_string();
        for &limb in self.limbs[..self.limbs.len() - 1].iter().rev() {
            out.push_str(&format!("{limb:09}"));
        }
        out
    }
}

impl Ord for BigUint {
    fn cmp(&self, other: &Self) -> Ordering {
        self.limbs
            .len()
            .cmp(&other.limbs.len())
            .then_with(|| self.limbs.iter().rev().cmp(other.limbs.iter().rev()))
    }
}

impl PartialOrd for BigUint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 非负最简有理数（分母恒正）；内部使用任意宽整数，彻底避免长片累计边界溢出。
#[derive(Clone)]
pub struct Rational {
    num: BigUint,
    den: BigUint,
    approx: f64,
}

impl Rational {
    pub fn new(num: i128, den: i128) -> Result<Self, TimelineError> {
        if num < 0 || den <= 0 {
            return Err(TimelineError::InvalidRational);
        }
        Self::from_big(
            BigUint::from_u128(num as u128),
            BigUint::from_u128(den as u128),
        )
    }

    pub fn zero() -> Self {
        Self {
            num: BigUint::zero(),
            den: BigUint::from_u64(1),
            approx: 0.0,
        }
    }

    pub fn from_u64(value: u64) -> Self {
        Self {
            num: BigUint::from_u64(value),
            den: BigUint::from_u64(1),
            approx: value as f64,
        }
    }

    fn from_big(num: BigUint, den: BigUint) -> Result<Self, TimelineError> {
        if den.is_zero() {
            return Err(TimelineError::InvalidRational);
        }
        if num.is_zero() {
            return Ok(Self::zero());
        }
        let gcd = BigUint::gcd(num.clone(), den.clone());
        let (reduced_num, _) = num.div_rem(&gcd).ok_or(TimelineError::Arithmetic)?;
        let (reduced_den, _) = den.div_rem(&gcd).ok_or(TimelineError::Arithmetic)?;
        Ok(Self::from_reduced(reduced_num, reduced_den))
    }

    fn from_reduced(num: BigUint, den: BigUint) -> Self {
        let approx = BigUint::ratio_approx(&num, &den);
        Self { num, den, approx }
    }

    pub fn is_zero(&self) -> bool {
        self.num.is_zero()
    }

    pub fn as_f64(&self) -> f64 {
        self.approx
    }

    pub fn checked_add(&self, other: &Self) -> Result<Self, TimelineError> {
        if self.is_zero() {
            return Ok(other.clone());
        }
        if other.is_zero() {
            return Ok(self.clone());
        }
        let g = BigUint::gcd(self.den.clone(), other.den.clone());
        let (b1, _) = self.den.div_rem(&g).ok_or(TimelineError::Arithmetic)?;
        let (d1, _) = other.den.div_rem(&g).ok_or(TimelineError::Arithmetic)?;
        let left = self.num.mul(&d1);
        let right = other.num.mul(&b1);
        let num = left.add(&right);
        let den = b1.mul(&other.den);
        let g2 = BigUint::gcd(num.clone(), g);
        let (num, _) = num.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        let (den, _) = den.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        Ok(Self::from_reduced(num, den))
    }

    pub fn checked_sub(&self, other: &Self) -> Result<Self, TimelineError> {
        if self == other {
            return Ok(Self::zero());
        }
        if self < other {
            return Err(TimelineError::Arithmetic);
        }
        if other.is_zero() {
            return Ok(self.clone());
        }
        let g = BigUint::gcd(self.den.clone(), other.den.clone());
        let (b1, _) = self.den.div_rem(&g).ok_or(TimelineError::Arithmetic)?;
        let (d1, _) = other.den.div_rem(&g).ok_or(TimelineError::Arithmetic)?;
        let left = self.num.mul(&d1);
        let right = other.num.mul(&b1);
        let num = left.sub(&right).ok_or(TimelineError::Arithmetic)?;
        let den = b1.mul(&other.den);
        let g2 = BigUint::gcd(num.clone(), g);
        let (num, _) = num.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        let (den, _) = den.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        Ok(Self::from_reduced(num, den))
    }

    pub fn checked_mul(&self, other: &Self) -> Result<Self, TimelineError> {
        if self.is_zero() || other.is_zero() {
            return Ok(Self::zero());
        }
        let g1 = BigUint::gcd(self.num.clone(), other.den.clone());
        let g2 = BigUint::gcd(other.num.clone(), self.den.clone());
        let (num1, _) = self.num.div_rem(&g1).ok_or(TimelineError::Arithmetic)?;
        let (den2, _) = other.den.div_rem(&g1).ok_or(TimelineError::Arithmetic)?;
        let (num2, _) = other.num.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        let (den1, _) = self.den.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        Ok(Self::from_reduced(num1.mul(&num2), den1.mul(&den2)))
    }

    pub fn checked_div(&self, other: &Self) -> Result<Self, TimelineError> {
        if other.is_zero() {
            return Err(TimelineError::InvalidRational);
        }
        if self.is_zero() {
            return Ok(Self::zero());
        }
        let g1 = BigUint::gcd(self.num.clone(), other.num.clone());
        let g2 = BigUint::gcd(other.den.clone(), self.den.clone());
        let (num1, _) = self.num.div_rem(&g1).ok_or(TimelineError::Arithmetic)?;
        let (den2, _) = other.num.div_rem(&g1).ok_or(TimelineError::Arithmetic)?;
        let (num2, _) = other.den.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        let (den1, _) = self.den.div_rem(&g2).ok_or(TimelineError::Arithmetic)?;
        Ok(Self::from_reduced(num1.mul(&num2), den1.mul(&den2)))
    }

    pub fn floor_u64(&self) -> Option<u64> {
        let (q, _) = self.num.div_rem(&self.den)?;
        q.to_u64_checked()
    }

    pub fn ceil_u64(&self) -> Option<u64> {
        let (q, r) = self.num.div_rem(&self.den)?;
        let q = if r.is_zero() {
            q
        } else {
            q.add(&BigUint::from_u64(1))
        };
        q.to_u64_checked()
    }
}

impl PartialEq for Rational {
    fn eq(&self, other: &Self) -> bool {
        self.num == other.num && self.den == other.den
    }
}

impl Eq for Rational {}

impl Hash for Rational {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.num.hash(state);
        self.den.hash(state);
    }
}

impl Ord for Rational {
    fn cmp(&self, other: &Self) -> Ordering {
        if self == other {
            return Ordering::Equal;
        }
        if self.approx.is_finite() && other.approx.is_finite() {
            let scale = self.approx.abs().max(other.approx.abs()).max(1.0);
            if (self.approx - other.approx).abs() > scale * 1e-12 {
                return self
                    .approx
                    .partial_cmp(&other.approx)
                    .expect("finite f64 comparison");
            }
        }
        self.num.mul(&other.den).cmp(&other.num.mul(&self.den))
    }
}

impl PartialOrd for Rational {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == BigUint::from_u64(1) {
            write!(f, "{}", self.num.to_decimal())
        } else {
            write!(f, "{}/{}", self.num.to_decimal(), self.den.to_decimal())
        }
    }
}

impl fmt::Debug for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl From<u64> for Rational {
    fn from(value: u64) -> Self {
        Self::from_u64(value)
    }
}

impl From<u32> for Rational {
    fn from(value: u32) -> Self {
        Self::from_u64(value as u64)
    }
}

// ── 源、片段与几何属性 ──────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FrameRate {
    Fps30,
    Fps60,
}

impl FrameRate {
    pub fn fps(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
        }
    }

    #[cfg(test)]
    fn as_rational(self) -> Rational {
        Rational::from_u64(self.fps() as u64)
    }
}

#[derive(Clone, Debug)]
pub enum SourceTiming {
    /// 源 CFR 帧率（精确正有理数帧/秒），独立于输出 30/60 帧率。
    Cfr(Rational),
    /// 源帧呈现时间戳（秒），必须严格递增且落在 `[0, duration)` 内；跨快照共享只读。
    Vfr(Arc<[Rational]>),
}

impl PartialEq for SourceTiming {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Cfr(a), Self::Cfr(b)) => a == b,
            (Self::Vfr(a), Self::Vfr(b)) => Arc::ptr_eq(a, b) || a[..] == b[..],
            _ => false,
        }
    }
}

impl Eq for SourceTiming {}

/// 源帧率入参：兼容既有 `FrameRate` 枚举，也接受精确正有理数（如 30000/1001、24、25）。
pub trait IntoSourceRate {
    fn into_source_rate(self) -> Result<Rational, TimelineError>;
}

impl IntoSourceRate for FrameRate {
    fn into_source_rate(self) -> Result<Rational, TimelineError> {
        Ok(Rational::from_u64(self.fps() as u64))
    }
}

impl IntoSourceRate for Rational {
    fn into_source_rate(self) -> Result<Rational, TimelineError> {
        if self.is_zero() {
            Err(TimelineError::InvalidSource)
        } else {
            Ok(self)
        }
    }
}

/// 素材在本进程中的唯一身份，由 `Source` 构造函数分配，随克隆保留。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct SourceId(u64);

impl SourceId {
    fn next() -> Result<Self, TimelineError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        loop {
            let current = NEXT.load(AtomicOrdering::Relaxed);
            let next = current.checked_add(1).ok_or(TimelineError::Arithmetic)?;
            if NEXT
                .compare_exchange_weak(
                    current,
                    next,
                    AtomicOrdering::Relaxed,
                    AtomicOrdering::Relaxed,
                )
                .is_ok()
            {
                return Ok(SourceId(current));
            }
        }
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// 稳定唯一素材 ID，跨剪切/复制/撤销保持不变，与展示标签分离。
    id: SourceId,
    /// 展示用标签（文件名等），不参与源身份识别。
    pub name: String,
    pub duration: Rational,
    pub timing: SourceTiming,
}

impl Source {
    pub fn cfr(
        name: impl Into<String>,
        duration: Rational,
        rate: impl IntoSourceRate,
    ) -> Result<Self, TimelineError> {
        let rate = rate.into_source_rate()?;
        let source = Self {
            id: SourceId::next()?,
            name: name.into(),
            duration,
            timing: SourceTiming::Cfr(rate),
        };
        source.validate()?;
        Ok(source)
    }

    pub fn vfr(
        name: impl Into<String>,
        duration: Rational,
        pts: Vec<Rational>,
    ) -> Result<Self, TimelineError> {
        let source = Self {
            id: SourceId::next()?,
            name: name.into(),
            duration,
            timing: SourceTiming::Vfr(Arc::from(pts)),
        };
        source.validate()?;
        Ok(source)
    }

    /// 返回供解码器注册与查找使用的进程内素材 ID。
    pub fn id(&self) -> SourceId {
        self.id
    }

    pub fn validate(&self) -> Result<(), TimelineError> {
        if self.duration.is_zero() {
            return Err(TimelineError::InvalidSource);
        }
        match &self.timing {
            SourceTiming::Cfr(rate) => {
                if rate.is_zero() {
                    return Err(TimelineError::InvalidSource);
                }
            }
            SourceTiming::Vfr(pts) => {
                if pts.is_empty() {
                    return Err(TimelineError::InvalidSource);
                }
                let mut previous: Option<&Rational> = None;
                for pts_value in pts.iter() {
                    if *pts_value >= self.duration {
                        return Err(TimelineError::InvalidSource);
                    }
                    if let Some(previous) = previous {
                        if *pts_value <= *previous {
                            return Err(TimelineError::InvalidSource);
                        }
                    }
                    previous = Some(pts_value);
                }
            }
        }
        Ok(())
    }

    /// 源时刻对应的源帧号：VFR 按源 PTS 取不大于该时刻的最后一帧，首帧前无帧；
    /// CFR 按精确有理帧率向下取整。
    pub fn frame_index(&self, source_time: &Rational) -> Option<usize> {
        if *source_time >= self.duration {
            return None;
        }
        match &self.timing {
            SourceTiming::Cfr(rate) => {
                let scaled = source_time.checked_mul(rate).ok()?;
                let frame = scaled.floor_u64()?;
                usize::try_from(frame).ok()
            }
            SourceTiming::Vfr(pts) => {
                if pts.is_empty() {
                    return None;
                }
                let pos = pts.partition_point(|pts_value| pts_value <= source_time);
                if pos == 0 {
                    None
                } else {
                    Some(pos - 1)
                }
            }
        }
    }

    #[cfg(test)]
    pub fn frame_time(&self, frame: usize) -> Option<Rational> {
        match &self.timing {
            SourceTiming::Cfr(rate) => {
                let frame = u64::try_from(frame).ok()?;
                if frame >= self.frame_count().ok()? {
                    return None;
                }
                Rational::from_u64(frame).checked_div(rate).ok()
            }
            SourceTiming::Vfr(pts) => pts.get(frame).cloned(),
        }
    }

    #[cfg(test)]
    pub fn frame_count(&self) -> Result<u64, TimelineError> {
        match &self.timing {
            SourceTiming::Cfr(rate) => {
                let scaled = self.duration.checked_mul(rate)?;
                scaled.ceil_u64().ok_or(TimelineError::ClockOverflow)
            }
            SourceTiming::Vfr(pts) => {
                u64::try_from(pts.len()).map_err(|_| TimelineError::ClockOverflow)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl NormRect {
    #[cfg(test)]
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Result<Self, TimelineError> {
        let rect = Self { x, y, w, h };
        rect.validate()?;
        Ok(rect)
    }

    pub fn validate(&self) -> Result<(), TimelineError> {
        let valid = self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.x >= 0.0
            && self.y >= 0.0
            && self.w > 0.0
            && self.h > 0.0
            && self.x + self.w <= 1.0
            && self.y + self.h <= 1.0;
        if valid {
            Ok(())
        } else {
            Err(TimelineError::InvalidRect)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct SegmentId(pub u64);

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub id: SegmentId,
    pub source: Source,
    /// 源区间半开 `[src_in, src_out)`。
    pub src_in: Rational,
    pub src_out: Rational,
    /// 有理倍率，范围 0.1–10。
    pub speed: Rational,
    pub muted: bool,
    pub crop: Option<NormRect>,
    pub mosaic: Vec<NormRect>,
}

impl Segment {
    pub fn trim_duration(&self) -> Result<Rational, TimelineError> {
        self.src_out
            .checked_sub(&self.src_in)
            .map_err(|_| TimelineError::InvalidSegmentRange)
    }

    pub fn output_duration(&self) -> Result<Rational, TimelineError> {
        self.trim_duration()?.checked_div(&self.speed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TrimSide {
    In,
    Out,
}

// ── 快照与输出布局 ──────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub segments: Vec<Segment>,
    pub selected: Option<SegmentId>,
    pub playhead: Rational,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub index: usize,
    pub id: SegmentId,
    pub start: Rational,
    pub end: Rational,
}

#[derive(Clone, Debug)]
pub struct Located<'a> {
    pub index: usize,
    pub segment: &'a Segment,
    pub source_time: Rational,
}

impl Located<'_> {
    pub fn source_frame_index(&self) -> Option<usize> {
        self.segment.source.frame_index(&self.source_time)
    }
}

// ── 时间轴 ──────────────────────────────────────────────────────────────────

pub struct Timeline {
    segments: Vec<Segment>,
    selected: Option<SegmentId>,
    playhead: Rational,
    next_id: u64,
    spans: Vec<Span>,
    total: Rational,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    pending: Option<Snapshot>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self::new()
    }
}

fn min_edge() -> Rational {
    Rational::new(1, 5).expect("constant 0.2s")
}

fn min_speed() -> Rational {
    Rational::new(1, 10).expect("constant 0.1x")
}

fn max_speed() -> Rational {
    Rational::new(10, 1).expect("constant 10x")
}

fn validate_speed(speed: &Rational) -> Result<(), TimelineError> {
    if *speed < min_speed() || *speed > max_speed() {
        return Err(TimelineError::InvalidSpeed);
    }
    Ok(())
}

fn validate_range(
    source_duration: &Rational,
    src_in: &Rational,
    src_out: &Rational,
) -> Result<Rational, TimelineError> {
    if *src_in >= *src_out || *src_out > *source_duration {
        return Err(TimelineError::InvalidSegmentRange);
    }
    src_out
        .checked_sub(src_in)
        .map_err(|_| TimelineError::InvalidSegmentRange)
}

fn validate_trim_bounds(
    source_duration: &Rational,
    src_in: &Rational,
    src_out: &Rational,
) -> Result<Rational, TimelineError> {
    let trim = validate_range(source_duration, src_in, src_out)?;
    if trim < min_edge() {
        return Err(TimelineError::TrimTooShort);
    }
    Ok(trim)
}

impl Timeline {
    pub fn new() -> Self {
        Self {
            segments: Vec::new(),
            selected: None,
            playhead: Rational::zero(),
            next_id: 1,
            spans: Vec::new(),
            total: Rational::zero(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            pending: None,
        }
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    pub fn segment(&self, id: SegmentId) -> Option<&Segment> {
        self.segments.iter().find(|segment| segment.id == id)
    }

    pub fn selected_id(&self) -> Option<SegmentId> {
        self.selected
    }

    pub fn selected_segment(&self) -> Option<&Segment> {
        self.selected.and_then(|id| self.segment(id))
    }

    pub fn playhead(&self) -> &Rational {
        &self.playhead
    }

    pub fn total(&self) -> Rational {
        self.total.clone()
    }

    /// 导出线程只需当前时间轴，避免逐段重放编辑、反复生成撤销快照。
    pub fn without_history(&self) -> Self {
        Self {
            segments: self.segments.clone(),
            selected: self.selected,
            playhead: self.playhead.clone(),
            next_id: self.next_id,
            spans: self.spans.clone(),
            total: self.total.clone(),
            ..Self::new()
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            segments: self.segments.clone(),
            selected: self.selected,
            playhead: self.playhead.clone(),
        }
    }

    #[cfg(test)]
    pub fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    #[cfg(test)]
    pub fn redo_len(&self) -> usize {
        self.redo_stack.len()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// 定位输出时刻：`[0, total)` 内返回所在段与精确源时刻；接点归右，`total`（EOF）返回 `None`。
    pub fn locate(&self, time: &Rational) -> Option<Located<'_>> {
        if self.spans.is_empty() || *time >= self.total {
            return None;
        }
        let index = self.spans.partition_point(|span| span.end <= *time);
        let span = self.spans.get(index)?;
        let segment = &self.segments[index];
        let delta = time
            .checked_sub(&span.start)
            .expect("locate: time is within span");
        let scaled = delta
            .checked_mul(&segment.speed)
            .expect("locate: speed is valid");
        let source_time = segment
            .src_in
            .checked_add(&scaled)
            .expect("locate: source time is valid");
        Some(Located {
            index,
            segment,
            source_time,
        })
    }

    /// 全片绝对帧号：`floor(t * fps)`。
    #[cfg(test)]
    pub fn frame_at(&self, time: &Rational, rate: FrameRate) -> Result<u64, TimelineError> {
        let scaled = time.checked_mul(&rate.as_rational())?;
        scaled.floor_u64().ok_or(TimelineError::ClockOverflow)
    }

    pub fn frame_time(frame: u64, rate: FrameRate) -> Rational {
        Rational::new(frame as i128, rate.fps() as i128).expect("fps is positive")
    }

    /// 按半开全区 `[0, total)` 覆盖的 CFR 帧总数：`ceil(total * fps)`。
    #[cfg(test)]
    pub fn frame_count(&self, rate: FrameRate) -> Result<u64, TimelineError> {
        let scaled = self.total.checked_mul(&rate.as_rational())?;
        scaled.ceil_u64().ok_or(TimelineError::ClockOverflow)
    }

    #[cfg(test)]
    pub fn locate_frame(&self, frame: u64, rate: FrameRate) -> Option<Located<'_>> {
        self.locate(&Self::frame_time(frame, rate))
    }

    /// 全片绝对 48k 样本号：`floor(t * 48000)`。
    #[cfg(test)]
    pub fn sample_at(&self, time: &Rational) -> Result<u64, TimelineError> {
        let scaled = time.checked_mul(&Rational::from_u64(SAMPLE_RATE as u64))?;
        scaled.floor_u64().ok_or(TimelineError::ClockOverflow)
    }

    pub fn sample_time(sample: u64) -> Rational {
        Rational::new(sample as i128, SAMPLE_RATE as i128).expect("sample rate is positive")
    }

    /// 按半开全区 `[0, total)` 覆盖的 48k 样本总数：`ceil(total * 48000)`。
    #[cfg(test)]
    pub fn sample_count(&self) -> Result<u64, TimelineError> {
        let scaled = self
            .total
            .checked_mul(&Rational::from_u64(SAMPLE_RATE as u64))?;
        scaled.ceil_u64().ok_or(TimelineError::ClockOverflow)
    }

    #[cfg(test)]
    pub fn locate_sample(&self, sample: u64) -> Option<Located<'_>> {
        self.locate(&Self::sample_time(sample))
    }

    pub fn select(&mut self, id: SegmentId) -> Result<(), TimelineError> {
        if self.segment(id).is_none() {
            return Err(TimelineError::UnknownSegment(id));
        }
        self.selected = Some(id);
        Ok(())
    }

    pub fn seek(&mut self, time: Rational) {
        self.playhead = if time > self.total {
            self.total.clone()
        } else {
            time
        };
    }

    pub fn append(
        &mut self,
        source: Source,
        src_in: Rational,
        src_out: Rational,
        speed: Rational,
    ) -> Result<SegmentId, TimelineError> {
        source.validate()?;
        let trim = validate_range(&source.duration, &src_in, &src_out)?;
        validate_speed(&speed)?;
        let duration = trim.checked_div(&speed)?;
        let next_id = self
            .next_id
            .checked_add(1)
            .ok_or(TimelineError::Arithmetic)?;
        let before = self.begin_mutation();
        let id = SegmentId(self.next_id);
        self.next_id = next_id;
        let start = self.total.clone();
        let end = start.checked_add(&duration)?;
        let index = self.segments.len();
        self.segments.push(Segment {
            id,
            source,
            src_in,
            src_out,
            speed,
            muted: false,
            crop: None,
            mosaic: Vec::new(),
        });
        self.spans.push(Span {
            index,
            id,
            start: start.clone(),
            end: end.clone(),
        });
        self.total = end;
        self.selected = Some(id);
        self.playhead = start;
        self.finish_mutation(before);
        Ok(id)
    }

    pub fn split(&mut self) -> Result<SegmentId, TimelineError> {
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        let segment_index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        let (locate_index, source_time) = {
            let located = self
                .locate(&self.playhead)
                .ok_or(TimelineError::PlayheadOutsideSelection)?;
            (located.index, located.source_time)
        };
        if locate_index != segment_index {
            return Err(TimelineError::PlayheadOutsideSelection);
        }
        let edge = min_edge();
        let (left_trim, right_trim) = {
            let segment = &self.segments[segment_index];
            let left = source_time
                .checked_sub(&segment.src_in)
                .map_err(|_| TimelineError::PlayheadOutsideSelection)?;
            let right = segment
                .src_out
                .checked_sub(&source_time)
                .map_err(|_| TimelineError::PlayheadOutsideSelection)?;
            (left, right)
        };
        if left_trim <= edge || right_trim <= edge {
            return Err(TimelineError::SplitMarginTooShort);
        }
        let next_id = self
            .next_id
            .checked_add(1)
            .ok_or(TimelineError::Arithmetic)?;
        let before = self.begin_mutation();
        let right_id = SegmentId(self.next_id);
        self.next_id = next_id;
        let mut right = self.segments[segment_index].clone();
        right.id = right_id;
        right.src_in = source_time.clone();
        self.segments[segment_index].src_out = source_time;
        self.segments.insert(segment_index + 1, right);
        self.selected = Some(right_id);
        self.rebuild_spans();
        self.clamp_playhead();
        self.finish_mutation(before);
        Ok(right_id)
    }

    pub fn delete(&mut self) -> Result<(), TimelineError> {
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        let join_time = self.spans[index].start.clone();
        let before = self.begin_mutation();
        self.segments.remove(index);
        self.selected = if self.segments.is_empty() {
            None
        } else {
            Some(self.segments[index.min(self.segments.len() - 1)].id)
        };
        self.playhead = join_time;
        self.rebuild_spans();
        self.clamp_playhead();
        self.finish_mutation(before);
        Ok(())
    }

    #[cfg(test)]
    pub fn toggle_mute(&mut self) -> Result<bool, TimelineError> {
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        let before = self.begin_mutation();
        let muted = {
            let segment = &mut self.segments[index];
            segment.muted = !segment.muted;
            segment.muted
        };
        self.finish_mutation(before);
        Ok(muted)
    }

    pub fn set_speed(&mut self, speed: Rational) -> Result<(), TimelineError> {
        validate_speed(&speed)?;
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        let before = self.begin_mutation();
        self.segments[index].speed = speed;
        self.rebuild_spans();
        self.clamp_playhead();
        self.finish_mutation(before);
        Ok(())
    }

    #[cfg(test)]
    pub fn trim_to(
        &mut self,
        id: SegmentId,
        src_in: Rational,
        src_out: Rational,
    ) -> Result<(), TimelineError> {
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == id)
            .ok_or(TimelineError::UnknownSegment(id))?;
        validate_trim_bounds(&self.segments[index].source.duration, &src_in, &src_out)?;
        let before = self.begin_mutation();
        {
            let segment = &mut self.segments[index];
            segment.src_in = src_in;
            segment.src_out = src_out;
        }
        self.rebuild_spans();
        self.clamp_playhead();
        self.finish_mutation(before);
        Ok(())
    }

    pub fn trim_drag(
        &mut self,
        id: SegmentId,
        side: TrimSide,
        target: Rational,
    ) -> Result<(), TimelineError> {
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == id)
            .ok_or(TimelineError::UnknownSegment(id))?;
        let edge = min_edge();
        let source_duration = self.segments[index].source.duration.clone();
        let (new_in, new_out) = {
            let segment = &self.segments[index];
            match side {
                TrimSide::In => {
                    let upper = if segment.src_out > edge {
                        segment
                            .src_out
                            .checked_sub(&edge)
                            .expect("trim: edge fits src_out")
                    } else {
                        Rational::zero()
                    };
                    let value = if target > upper { upper } else { target };
                    (value, segment.src_out.clone())
                }
                TrimSide::Out => {
                    let lower = segment
                        .src_in
                        .checked_add(&edge)
                        .expect("trim: src_in plus edge is valid");
                    let value = if target < lower { lower } else { target };
                    let value = if value > source_duration {
                        source_duration.clone()
                    } else {
                        value
                    };
                    (segment.src_in.clone(), value)
                }
            }
        };
        let unchanged =
            self.segments[index].src_in == new_in && self.segments[index].src_out == new_out;
        if unchanged {
            return Ok(());
        }
        validate_trim_bounds(&source_duration, &new_in, &new_out)?;
        let before = self.begin_mutation();
        {
            let segment = &mut self.segments[index];
            segment.src_in = new_in;
            segment.src_out = new_out;
        }
        self.rebuild_spans();
        self.clamp_playhead();
        self.finish_mutation(before);
        Ok(())
    }

    pub fn set_crop(&mut self, crop: Option<NormRect>) -> Result<(), TimelineError> {
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        if let Some(rect) = &crop {
            rect.validate().map_err(|_| TimelineError::InvalidCrop)?;
        }
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        if self.segments[index].crop == crop {
            return Ok(());
        }
        let before = self.begin_mutation();
        self.segments[index].crop = crop;
        self.finish_mutation(before);
        Ok(())
    }

    pub fn add_mosaic(&mut self, rect: NormRect) -> Result<(), TimelineError> {
        rect.validate().map_err(|_| TimelineError::InvalidMosaic)?;
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        if self.segments[index].mosaic.len() >= MAX_MOSAICS {
            return Err(TimelineError::MosaicLimitReached);
        }
        let before = self.begin_mutation();
        self.segments[index].mosaic.push(rect);
        self.finish_mutation(before);
        Ok(())
    }

    pub fn clear_mosaic(&mut self) -> Result<(), TimelineError> {
        let selected = self.selected.ok_or(TimelineError::NoSelection)?;
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == selected)
            .ok_or(TimelineError::NoSelection)?;
        if self.segments[index].mosaic.is_empty() {
            return Ok(());
        }
        let before = self.begin_mutation();
        self.segments[index].mosaic.clear();
        self.finish_mutation(before);
        Ok(())
    }

    pub fn move_segment(&mut self, id: SegmentId, delta: i32) -> Result<(), TimelineError> {
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == id)
            .ok_or(TimelineError::UnknownSegment(id))?;
        let target = index as i64 + i64::from(delta);
        if target < 0 || target >= self.segments.len() as i64 {
            return Err(TimelineError::InvalidReorder);
        }
        self.reorder_segment(id, target as usize)
    }

    pub fn reorder_segment(
        &mut self,
        id: SegmentId,
        target_index: usize,
    ) -> Result<(), TimelineError> {
        let index = self
            .segments
            .iter()
            .position(|segment| segment.id == id)
            .ok_or(TimelineError::UnknownSegment(id))?;
        if target_index >= self.segments.len() {
            return Err(TimelineError::InvalidReorder);
        }
        if target_index == index {
            return Ok(());
        }
        let before = self.begin_mutation();
        let segment = self.segments.remove(index);
        self.segments.insert(target_index, segment);
        self.selected = Some(id);
        self.rebuild_spans();
        self.clamp_playhead();
        self.finish_mutation(before);
        Ok(())
    }

    /// 开始一次连续手势（拖动修剪、滑条变速、裁剪/马赛克拖动）。
    pub fn begin_edit(&mut self) -> Result<(), TimelineError> {
        if self.pending.is_some() {
            return Err(TimelineError::EditInProgress);
        }
        self.pending = Some(self.snapshot());
        Ok(())
    }

    /// 结束连续手势；仅当快照确实变化时压入一条撤销记录并清空重做。
    pub fn end_edit(&mut self) -> Result<bool, TimelineError> {
        let before = self.pending.take().ok_or(TimelineError::NoEditInProgress)?;
        if self.matches_snapshot(&before) {
            return Ok(false);
        }
        self.push_undo(before);
        self.redo_stack.clear();
        Ok(true)
    }

    pub fn undo(&mut self) -> Result<bool, TimelineError> {
        if self.pending.is_some() {
            return Err(TimelineError::EditInProgress);
        }
        let previous = match self.undo_stack.pop() {
            Some(snapshot) => snapshot,
            None => return Ok(false),
        };
        self.redo_stack.push(self.snapshot());
        self.apply_snapshot(previous);
        Ok(true)
    }

    pub fn redo(&mut self) -> Result<bool, TimelineError> {
        if self.pending.is_some() {
            return Err(TimelineError::EditInProgress);
        }
        let next = match self.redo_stack.pop() {
            Some(snapshot) => snapshot,
            None => return Ok(false),
        };
        self.push_undo(self.snapshot());
        self.apply_snapshot(next);
        Ok(true)
    }

    fn begin_mutation(&self) -> Option<Snapshot> {
        if self.pending.is_some() {
            None
        } else {
            Some(self.snapshot())
        }
    }

    fn finish_mutation(&mut self, before: Option<Snapshot>) {
        let before = match before {
            Some(snapshot) => snapshot,
            None => return,
        };
        if !self.matches_snapshot(&before) {
            self.push_undo(before);
            self.redo_stack.clear();
        }
    }

    fn matches_snapshot(&self, snapshot: &Snapshot) -> bool {
        self.selected == snapshot.selected
            && self.playhead == snapshot.playhead
            && self.segments == snapshot.segments
    }

    fn push_undo(&mut self, snapshot: Snapshot) {
        self.undo_stack.push(snapshot);
        if self.undo_stack.len() > HISTORY_LIMIT {
            self.undo_stack.remove(0);
        }
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.segments = snapshot.segments;
        self.playhead = snapshot.playhead;
        self.selected = snapshot
            .selected
            .filter(|id| self.segments.iter().any(|segment| segment.id == *id))
            .or_else(|| self.segments.first().map(|segment| segment.id));
        self.rebuild_spans();
        self.clamp_playhead();
    }

    fn clamp_playhead(&mut self) {
        if self.playhead > self.total {
            self.playhead = self.total.clone();
        }
    }

    fn rebuild_spans(&mut self) {
        let mut spans = Vec::with_capacity(self.segments.len());
        let mut cursor = Rational::zero();
        for (index, segment) in self.segments.iter().enumerate() {
            let duration = segment
                .output_duration()
                .expect("timeline invariant: validated segment duration");
            let end = cursor
                .checked_add(&duration)
                .expect("timeline invariant: checked span end");
            spans.push(Span {
                index,
                id: segment.id,
                start: cursor.clone(),
                end: end.clone(),
            });
            cursor = end;
        }
        self.total = cursor;
        self.spans = spans;
    }
}

// ── 测试 ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn r(num: i128, den: i128) -> Rational {
        Rational::new(num, den).unwrap()
    }

    fn cfr_source(duration: i128) -> Source {
        Source::cfr("源.mp4", r(duration, 1), FrameRate::Fps30).unwrap()
    }

    fn vfr_pts(source: &Source) -> &Arc<[Rational]> {
        match &source.timing {
            SourceTiming::Vfr(pts) => pts,
            SourceTiming::Cfr(_) => panic!("expected VFR source"),
        }
    }

    fn vfr_pts_ptr(source: &Source) -> *const [Rational] {
        Arc::as_ptr(vfr_pts(source))
    }

    #[test]
    fn export_copy_freezes_effects_and_spans_without_history() {
        let mut timeline = Timeline::new();
        timeline.append(cfr_source(5), r(0, 1), r(4, 1), r(3, 2)).unwrap();
        let area = NormRect::new(0.1, 0.2, 0.5, 0.5).unwrap();
        timeline.set_crop(Some(area)).unwrap();
        timeline.add_mosaic(area).unwrap();
        let copy = timeline.without_history();
        assert_eq!(copy.snapshot(), timeline.snapshot());
        assert_eq!(copy.spans(), timeline.spans());
        assert_eq!(copy.total(), timeline.total());
        assert_eq!((copy.undo_len(), copy.redo_len()), (0, 0));
        timeline.delete().unwrap();
        assert_eq!(copy.segments()[0].mosaic, [area]);
    }

    const MEM_CHILD_ENV: &str = "TIMELINE_MEM_CHILD";

    fn assert_error_no_change(
        timeline: &mut Timeline,
        edit: impl FnOnce(&mut Timeline) -> Result<(), TimelineError>,
    ) {
        let before = timeline.snapshot();
        let total = timeline.total();
        let spans = timeline.spans().to_vec();
        let undo = timeline.undo_len();
        let redo = timeline.redo_len();
        assert!(edit(timeline).is_err());
        assert_eq!(timeline.snapshot(), before);
        assert_eq!(timeline.total(), total);
        assert_eq!(timeline.spans(), spans.as_slice());
        assert_eq!(timeline.undo_len(), undo);
        assert_eq!(timeline.redo_len(), redo);
    }

    #[test]
    fn empty_timeline_is_safe() {
        let mut timeline = Timeline::new();
        assert_eq!(timeline.total(), r(0, 1));
        assert!(timeline.spans().is_empty());
        assert_eq!(timeline.selected_id(), None);
        assert_eq!(*timeline.playhead(), r(0, 1));
        assert!(timeline.locate(&r(0, 1)).is_none());
        assert_eq!(timeline.frame_count(FrameRate::Fps30).unwrap(), 0);
        assert_eq!(timeline.frame_count(FrameRate::Fps60).unwrap(), 0);
        assert_eq!(timeline.sample_count().unwrap(), 0);
        assert!(!timeline.can_undo());
        assert!(!timeline.can_redo());
        assert_eq!(timeline.undo().unwrap(), false);
        assert_eq!(timeline.redo().unwrap(), false);

        let snapshot = timeline.snapshot();
        assert!(timeline.split().is_err());
        assert!(timeline.delete().is_err());
        assert!(timeline.toggle_mute().is_err());
        assert!(timeline.set_speed(r(2, 1)).is_err());
        assert!(timeline.set_crop(None).is_err());
        assert!(timeline
            .add_mosaic(NormRect::new(0.1, 0.1, 0.2, 0.2).unwrap())
            .is_err());
        assert!(timeline.clear_mosaic().is_err());
        timeline.seek(r(5, 1));
        assert_eq!(*timeline.playhead(), r(0, 1));
        assert_eq!(timeline.snapshot(), snapshot);
        assert_eq!(timeline.undo_len(), 0);
    }

    #[test]
    fn append_keeps_order_and_reorders_stably() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let b = timeline
            .append(source.clone(), r(0, 1), r(3, 1), r(1, 1))
            .unwrap();
        let c = timeline.append(source, r(0, 1), r(4, 1), r(1, 1)).unwrap();
        assert_eq!((a, b, c), (SegmentId(1), SegmentId(2), SegmentId(3)));
        assert_eq!(timeline.total(), r(9, 1));
        assert_eq!(timeline.selected_id(), Some(c));
        assert_eq!(*timeline.playhead(), r(5, 1));
        assert_eq!(
            timeline
                .spans()
                .iter()
                .map(|span| (span.start.clone(), span.end.clone()))
                .collect::<Vec<_>>(),
            vec![(r(0, 1), r(2, 1)), (r(2, 1), r(5, 1)), (r(5, 1), r(9, 1)),]
        );

        timeline.move_segment(a, 1).unwrap();
        assert_eq!(
            timeline.segments().iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![b, a, c]
        );
        assert_eq!(timeline.selected_id(), Some(a));
        assert_eq!(timeline.total(), r(9, 1));
        assert_eq!(
            timeline
                .spans()
                .iter()
                .map(|span| span.id)
                .collect::<Vec<_>>(),
            vec![b, a, c]
        );

        timeline.move_segment(c, -2).unwrap();
        assert_eq!(
            timeline.segments().iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![c, b, a]
        );
        assert_eq!(
            timeline
                .spans()
                .iter()
                .map(|span| (span.start.clone(), span.end.clone()))
                .collect::<Vec<_>>(),
            vec![(r(0, 1), r(4, 1)), (r(4, 1), r(7, 1)), (r(7, 1), r(9, 1)),]
        );
        assert_error_no_change(&mut timeline, |t| t.move_segment(b, -5));

        timeline.reorder_segment(a, 0).unwrap();
        assert_eq!(
            timeline.segments().iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![a, c, b]
        );
        assert_eq!(timeline.selected_id(), Some(a));
        assert_eq!(
            timeline
                .spans()
                .iter()
                .map(|span| (span.start.clone(), span.end.clone()))
                .collect::<Vec<_>>(),
            vec![(r(0, 1), r(2, 1)), (r(2, 1), r(6, 1)), (r(6, 1), r(9, 1)),]
        );
        assert_error_no_change(&mut timeline, |t| t.reorder_segment(a, 99));
        assert_error_no_change(&mut timeline, |t| t.reorder_segment(SegmentId(999), 0));
    }

    #[test]
    fn segment_ids_stay_stable_across_undo_redo_and_new_edits() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(10, 1), r(1, 1))
            .unwrap();
        timeline.seek(r(2, 1));
        let right = timeline.split().unwrap();
        assert_eq!(a, SegmentId(1));
        assert_eq!(right, SegmentId(2));

        timeline.undo().unwrap();
        assert_eq!(timeline.segments().len(), 1);
        assert_eq!(timeline.segments()[0].id, a);
        timeline.redo().unwrap();
        assert_eq!(timeline.segments()[1].id, right);

        timeline.undo().unwrap();
        let fresh = timeline.append(source, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        assert_eq!(fresh, SegmentId(3)); // 撤销分支已用过的 ID 不复用
        assert!(timeline
            .segments()
            .iter()
            .all(|segment| segment.id != right));
    }

    #[test]
    fn join_belongs_right_and_total_is_seven_seconds() {
        let mut timeline = Timeline::new();
        let first_source = cfr_source(8);
        let second_source = Source::cfr("续.mp4", r(4, 1), FrameRate::Fps30).unwrap();
        let first = timeline
            .append(first_source, r(2, 1), r(8, 1), r(2, 1))
            .unwrap();
        let second = timeline
            .append(second_source, r(0, 1), r(4, 1), r(1, 1))
            .unwrap();
        assert_eq!(timeline.total(), r(7, 1));
        assert_eq!(timeline.spans()[0].end, r(3, 1));
        assert_eq!(timeline.spans()[1].start, r(3, 1));
        assert_eq!(timeline.spans()[1].end, r(7, 1));

        let at_start = timeline.locate(&r(0, 1)).unwrap();
        assert_eq!(at_start.index, 0);
        assert_eq!(at_start.segment.id, first);
        assert_eq!(at_start.source_time, r(2, 1));

        let at_one = timeline.locate(&r(1, 1)).unwrap();
        assert_eq!(at_one.index, 0);
        assert_eq!(at_one.source_time, r(4, 1));

        let at_join = timeline.locate(&r(3, 1)).unwrap();
        assert_eq!(at_join.index, 1);
        assert_eq!(at_join.segment.id, second);
        assert_eq!(at_join.source_time, r(0, 1));

        let before_end = timeline.locate(&r(6999, 1000)).unwrap();
        assert_eq!(before_end.index, 1);
        assert_eq!(before_end.source_time, r(3999, 1000));
        assert!(before_end.source_time < r(4, 1));

        // 半开源区间：末尾 total 是 EOF，不是最后一段。
        assert!(timeline.locate(&r(7, 1)).is_none());
        assert!(timeline.locate(&r(8, 1)).is_none());

        assert_eq!(timeline.frame_count(FrameRate::Fps30).unwrap(), 210);
        assert_eq!(timeline.frame_count(FrameRate::Fps60).unwrap(), 420);
        assert_eq!(timeline.sample_count().unwrap(), 336_000);
        assert_eq!(timeline.frame_at(&r(3, 1), FrameRate::Fps30).unwrap(), 90);
        assert_eq!(timeline.frame_at(&r(3, 1), FrameRate::Fps60).unwrap(), 180);
        assert_eq!(timeline.sample_at(&r(3, 1)).unwrap(), 144_000);

        let frame90 = timeline.locate_frame(90, FrameRate::Fps30).unwrap();
        assert_eq!(frame90.segment.id, second);
        assert_eq!(frame90.source_time, r(0, 1));
        let frame180 = timeline.locate_frame(180, FrameRate::Fps60).unwrap();
        assert_eq!(frame180.segment.id, second);
        assert_eq!(frame180.source_time, r(0, 1));
        let sample144k = timeline.locate_sample(144_000).unwrap();
        assert_eq!(sample144k.segment.id, second);
        assert_eq!(sample144k.source_time, r(0, 1));
        assert!(timeline.locate_frame(210, FrameRate::Fps30).is_none());
        assert!(timeline.locate_sample(336_000).is_none());
    }

    #[test]
    fn split_at_one_second_output_maps_to_source_four_and_inherits_attributes() {
        let mut timeline = Timeline::new();
        let source = cfr_source(8);
        let left = timeline.append(source, r(2, 1), r(8, 1), r(2, 1)).unwrap();
        let second_source = Source::cfr("续.mp4", r(4, 1), FrameRate::Fps30).unwrap();
        timeline
            .append(second_source, r(0, 1), r(4, 1), r(1, 1))
            .unwrap();

        timeline.select(left).unwrap();
        timeline.toggle_mute().unwrap();
        let crop = NormRect::new(0.1, 0.1, 0.8, 0.8).unwrap();
        timeline.set_crop(Some(crop)).unwrap();
        let mosaic1 = NormRect::new(0.2, 0.2, 0.1, 0.1).unwrap();
        let mosaic2 = NormRect::new(0.5, 0.5, 0.2, 0.2).unwrap();
        timeline.add_mosaic(mosaic1).unwrap();
        timeline.add_mosaic(mosaic2).unwrap();
        timeline.seek(r(1, 1));

        let right = timeline.split().unwrap();
        assert_eq!(timeline.segments().len(), 3);
        assert_eq!(timeline.total(), r(7, 1));
        assert_eq!(timeline.selected_id(), Some(right));
        assert_eq!(*timeline.playhead(), r(1, 1));

        let left_seg = timeline.segment(left).unwrap().clone();
        let right_seg = timeline.segment(right).unwrap().clone();
        assert_ne!(left_seg.id, right_seg.id);
        assert_eq!(left_seg.src_in, r(2, 1));
        assert_eq!(left_seg.src_out, r(4, 1));
        assert_eq!(right_seg.src_in, r(4, 1));
        assert_eq!(right_seg.src_out, r(8, 1));
        assert_eq!(right_seg.source, left_seg.source);
        assert_eq!(right_seg.speed, r(2, 1));
        assert_eq!(right_seg.muted, true);
        assert_eq!(right_seg.crop, Some(crop));
        assert_eq!(right_seg.mosaic, vec![mosaic1, mosaic2]);

        assert_eq!(
            timeline
                .spans()
                .iter()
                .map(|span| (span.start.clone(), span.end.clone()))
                .collect::<Vec<_>>(),
            vec![(r(0, 1), r(1, 1)), (r(1, 1), r(3, 1)), (r(3, 1), r(7, 1)),]
        );
        let boundary = timeline.locate(&r(1, 1)).unwrap();
        assert_eq!(boundary.index, 1);
        assert_eq!(boundary.segment.id, right);
        assert_eq!(boundary.source_time, r(4, 1));
    }

    #[test]
    fn split_enforces_strict_0_2s_margin_and_selection_match() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let id = timeline.append(source, r(0, 1), r(1, 1), r(2, 1)).unwrap();
        timeline.seek(r(1, 10));
        assert_error_no_change(&mut timeline, |t| t.split().map(|_| ()));

        timeline.seek(r(45, 100));
        assert_error_no_change(&mut timeline, |t| t.split().map(|_| ()));

        timeline.seek(r(0, 1));
        assert_error_no_change(&mut timeline, |t| t.split().map(|_| ()));

        timeline.seek(r(1, 2));
        assert_error_no_change(&mut timeline, |t| t.split().map(|_| ()));

        timeline.seek(r(1, 5)); // 输出 0.2s -> 源 0.4s，两侧 0.4/0.6 均严格大于 0.2s
        let right = timeline.split().unwrap();
        let left_seg = timeline.segment(id).unwrap();
        let right_seg = timeline.segment(right).unwrap();
        assert_eq!(left_seg.src_out, r(2, 5));
        assert_eq!(right_seg.src_in, r(2, 5));
        assert_eq!(timeline.selected_id(), Some(right));
        assert_eq!(timeline.locate(&r(1, 5)).unwrap().segment.id, right);

        // 播放头在右段内部但选中的是左段：不得分割。
        timeline.select(id).unwrap();
        assert_error_no_change(&mut timeline, |t| t.split().map(|_| ()));
    }

    #[test]
    fn trim_drag_clamps_to_0_2s_and_commits_once_per_drag() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let id = timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        let base_undo = timeline.undo_len();

        timeline.begin_edit().unwrap();
        timeline.trim_drag(id, TrimSide::In, r(1, 1)).unwrap();
        timeline.trim_drag(id, TrimSide::In, r(2, 1)).unwrap();
        timeline.trim_drag(id, TrimSide::Out, r(9, 1)).unwrap();
        timeline.trim_drag(id, TrimSide::Out, r(8, 1)).unwrap();
        assert_eq!(timeline.undo_len(), base_undo);
        assert_eq!(timeline.end_edit().unwrap(), true);
        assert_eq!(timeline.undo_len(), base_undo + 1);
        {
            let segment = timeline.segment(id).unwrap();
            assert_eq!(segment.src_in, r(2, 1));
            assert_eq!(segment.src_out, r(8, 1));
            assert_eq!(timeline.total(), r(6, 1));
        }
        assert_eq!(timeline.undo().unwrap(), true);
        assert_eq!(timeline.segment(id).unwrap().src_in, r(0, 1));
        assert_eq!(timeline.segment(id).unwrap().src_out, r(10, 1));
        assert_eq!(timeline.redo().unwrap(), true);
        assert_eq!(timeline.segment(id).unwrap().src_in, r(2, 1));
        assert_eq!(timeline.segment(id).unwrap().src_out, r(8, 1));

        // 拖过头时夹在 0.2s，不会变负或倒置。
        timeline.begin_edit().unwrap();
        timeline.trim_drag(id, TrimSide::In, r(100, 1)).unwrap();
        assert_eq!(timeline.segment(id).unwrap().src_in, r(39, 5)); // 8 - 0.2
        assert_eq!(
            timeline.segment(id).unwrap().trim_duration().unwrap(),
            r(1, 5)
        );
        timeline.trim_drag(id, TrimSide::Out, r(0, 1)).unwrap();
        assert_eq!(timeline.segment(id).unwrap().src_out, r(8, 1));
        assert_eq!(
            timeline.segment(id).unwrap().trim_duration().unwrap(),
            r(1, 5)
        );
        timeline.end_edit().unwrap();

        // 直接 trim_to 严格校验至少 0.2s。
        let snapshot = timeline.snapshot();
        assert_eq!(
            timeline.trim_to(id, r(7, 1), r(719, 100)),
            Err(TimelineError::TrimTooShort)
        );
        assert_eq!(timeline.snapshot(), snapshot);
        timeline.trim_to(id, r(0, 1), r(1, 5)).unwrap();
        assert_eq!(
            timeline.segment(id).unwrap().trim_duration().unwrap(),
            r(1, 5)
        );
        assert_eq!(timeline.total(), r(1, 5));
    }

    #[test]
    fn delete_selection_stops_at_join_and_empties_cleanly() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(2, 1), r(1, 1))
            .unwrap();
        let b = timeline
            .append(source.clone(), r(0, 1), r(3, 1), r(1, 1))
            .unwrap();
        let c = timeline.append(source, r(0, 1), r(4, 1), r(1, 1)).unwrap();
        assert_eq!(timeline.total(), r(9, 1));

        timeline.select(b).unwrap();
        timeline.seek(r(7, 1));
        timeline.delete().unwrap();
        assert_eq!(timeline.total(), r(6, 1));
        assert_eq!(
            timeline.segments().iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![a, c]
        );
        assert_eq!(timeline.selected_id(), Some(c));
        assert_eq!(*timeline.playhead(), r(2, 1)); // 停在被删段起点（前后接点）
        let at_join = timeline.locate(&r(2, 1)).unwrap();
        assert_eq!(at_join.segment.id, c);
        assert_eq!(at_join.source_time, r(0, 1));

        timeline.delete().unwrap(); // 删除当前最后一段 c
        assert_eq!(timeline.total(), r(2, 1));
        assert_eq!(timeline.selected_id(), Some(a)); // 自动回退到前一段
        assert_eq!(*timeline.playhead(), r(2, 1)); // 停在末尾 EOF
        assert!(timeline.locate(&r(2, 1)).is_none());

        timeline.delete().unwrap(); // 删空
        assert_eq!(timeline.total(), r(0, 1));
        assert_eq!(timeline.selected_id(), None);
        assert_eq!(*timeline.playhead(), r(0, 1));
        assert!(timeline.spans().is_empty());
        assert!(timeline.locate(&r(0, 1)).is_none());

        assert_eq!(timeline.undo().unwrap(), true);
        assert_eq!(timeline.segments().len(), 1);
        assert_eq!(timeline.undo().unwrap(), true);
        assert_eq!(timeline.segments().len(), 2);
        assert_eq!(timeline.undo().unwrap(), true);
        assert_eq!(timeline.segments().len(), 3);
        assert_eq!(timeline.total(), r(9, 1));
    }

    #[test]
    fn mute_toggles_on_selected_segment_with_history() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let id = timeline.append(source, r(0, 1), r(4, 1), r(1, 1)).unwrap();
        timeline.select(id).unwrap();

        assert_eq!(timeline.toggle_mute().unwrap(), true);
        assert!(timeline.segments()[0].muted);
        assert!(timeline.locate(&r(1, 1)).unwrap().segment.muted);
        assert_eq!(timeline.toggle_mute().unwrap(), false);
        assert!(!timeline.segments()[0].muted);

        assert_eq!(timeline.undo().unwrap(), true);
        assert!(timeline.segments()[0].muted);
        assert_eq!(timeline.redo().unwrap(), true);
        assert!(!timeline.segments()[0].muted);
    }

    #[test]
    fn crop_and_mosaic_validate_and_reject_fourth() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let id = timeline.append(source, r(0, 1), r(4, 1), r(1, 1)).unwrap();
        timeline.select(id).unwrap();
        let base_undo = timeline.undo_len();

        let crop = NormRect::new(0.1, 0.1, 0.8, 0.8).unwrap();
        timeline.set_crop(Some(crop)).unwrap();
        assert_eq!(timeline.segment(id).unwrap().crop, Some(crop));
        assert_eq!(timeline.undo_len(), base_undo + 1);
        timeline.set_crop(Some(crop)).unwrap();
        assert_eq!(timeline.undo_len(), base_undo + 1); // 同值不新增历史

        let m1 = NormRect::new(0.1, 0.1, 0.1, 0.1).unwrap();
        let m2 = NormRect::new(0.2, 0.2, 0.1, 0.1).unwrap();
        let m3 = NormRect::new(0.3, 0.3, 0.1, 0.1).unwrap();
        let m4 = NormRect::new(0.4, 0.4, 0.1, 0.1).unwrap();
        timeline.add_mosaic(m1).unwrap();
        timeline.add_mosaic(m2).unwrap();
        timeline.add_mosaic(m3).unwrap();
        assert_eq!(timeline.segment(id).unwrap().mosaic, vec![m1, m2, m3]);
        let before_limit = timeline.snapshot();
        let undo_before_limit = timeline.undo_len();
        let redo_before_limit = timeline.redo_len();
        assert_eq!(
            timeline.add_mosaic(m4),
            Err(TimelineError::MosaicLimitReached)
        );
        assert_eq!(timeline.snapshot(), before_limit);
        assert_eq!(timeline.segment(id).unwrap().mosaic, vec![m1, m2, m3]);
        assert_eq!(timeline.segment(id).unwrap().mosaic.len(), MAX_MOSAICS);
        assert_eq!(timeline.undo_len(), undo_before_limit);
        assert_eq!(timeline.redo_len(), redo_before_limit);

        // 栈顶仍是第三次添加：撤销回到前两处，重做恢复三处且不含被拒的第四处。
        timeline.undo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().mosaic, vec![m1, m2]);
        timeline.redo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().mosaic, vec![m1, m2, m3]);

        // 重做栈非空时触发上限错误，也不得清空或污染重做栈。
        let crop2 = NormRect::new(0.2, 0.2, 0.6, 0.6).unwrap();
        timeline.set_crop(Some(crop2)).unwrap();
        timeline.undo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().crop, Some(crop));
        let redo_before_limit = timeline.redo_len();
        assert!(redo_before_limit > 0);
        assert_eq!(
            timeline.add_mosaic(m4),
            Err(TimelineError::MosaicLimitReached)
        );
        assert_eq!(timeline.redo_len(), redo_before_limit);
        timeline.redo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().crop, Some(crop2));
        assert_eq!(timeline.segment(id).unwrap().mosaic, vec![m1, m2, m3]);

        timeline.clear_mosaic().unwrap();
        assert!(timeline.segment(id).unwrap().mosaic.is_empty());
        timeline.undo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().mosaic, vec![m1, m2, m3]);
        timeline.set_crop(None).unwrap();
        assert_eq!(timeline.segment(id).unwrap().crop, None);
    }

    #[test]
    fn history_holds_80_steps_including_selection_and_playhead() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(10, 1), r(1, 1))
            .unwrap();
        let b = timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        let mut before_states = Vec::with_capacity(85);
        let mut after_states = Vec::with_capacity(85);

        for i in 0..85 {
            let id = if i % 2 == 0 { a } else { b };
            timeline.select(id).unwrap();
            timeline.seek(r((i % 5) as i128, 1));
            before_states.push(timeline.snapshot());
            timeline.set_speed(r(10 + i as i128, 10)).unwrap();
            after_states.push(timeline.snapshot());
        }
        assert_eq!(timeline.undo_len(), HISTORY_LIMIT);
        assert_eq!(timeline.snapshot(), after_states[84]);

        for k in (5..85).rev() {
            assert_eq!(timeline.undo().unwrap(), true);
            assert_eq!(timeline.snapshot(), before_states[k]);
        }
        assert_eq!(timeline.undo().unwrap(), false);
        assert_eq!(timeline.snapshot(), before_states[5]);
        assert_eq!(timeline.redo_len(), HISTORY_LIMIT);

        for k in 6..85 {
            assert_eq!(timeline.redo().unwrap(), true);
            assert_eq!(timeline.snapshot(), before_states[k]);
        }
        assert_eq!(timeline.redo().unwrap(), true);
        assert_eq!(timeline.snapshot(), after_states[84]);
        assert_eq!(timeline.redo().unwrap(), false);
        assert_eq!(timeline.snapshot(), after_states[84]);
    }

    #[test]
    fn speed_and_crop_drag_also_commit_once_per_gesture() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let id = timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        timeline.seek(r(8, 1));
        let base = timeline.undo_len();

        timeline.begin_edit().unwrap();
        timeline.set_speed(r(3, 2)).unwrap();
        timeline.set_speed(r(2, 1)).unwrap();
        assert_eq!(timeline.undo_len(), base);
        assert_eq!(timeline.end_edit().unwrap(), true);
        assert_eq!(timeline.undo_len(), base + 1);
        assert_eq!(timeline.total(), r(5, 1)); // 8s 播放头随缩总时长夹到 5s
        assert_eq!(*timeline.playhead(), r(5, 1));

        timeline.begin_edit().unwrap();
        timeline.set_speed(r(3, 2)).unwrap();
        timeline.set_speed(r(2, 1)).unwrap();
        assert_eq!(timeline.end_edit().unwrap(), false); // 拖回原值不产生历史
        assert_eq!(timeline.undo_len(), base + 1);

        timeline.undo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().speed, r(1, 1));
        assert_eq!(*timeline.playhead(), r(8, 1)); // 撤销恢复手势开始时的播放头快照

        timeline.begin_edit().unwrap();
        timeline
            .set_crop(Some(NormRect::new(0.1, 0.1, 0.8, 0.8).unwrap()))
            .unwrap();
        timeline
            .set_crop(Some(NormRect::new(0.2, 0.2, 0.6, 0.6).unwrap()))
            .unwrap();
        assert_eq!(timeline.end_edit().unwrap(), true);
        assert_eq!(timeline.undo_len(), base + 1);
        assert_eq!(
            timeline.segment(id).unwrap().crop,
            Some(NormRect::new(0.2, 0.2, 0.6, 0.6).unwrap())
        );
        timeline.undo().unwrap();
        assert_eq!(timeline.segment(id).unwrap().crop, None);
    }

    #[test]
    fn new_edit_clears_redo_and_redo_restores_selection_playhead() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(10, 1), r(1, 1))
            .unwrap();
        let _b = timeline.append(source, r(0, 1), r(5, 1), r(1, 1)).unwrap();
        let after_b = timeline.snapshot();
        timeline.select(a).unwrap();
        timeline.seek(r(12, 1)); // seek 夹到 total 15s
        assert_eq!(*timeline.playhead(), r(12, 1));
        let before_undo = timeline.snapshot();

        assert_eq!(timeline.undo().unwrap(), true);
        assert_eq!(timeline.segments().len(), 1);
        assert_eq!(timeline.redo_len(), 1);
        assert_eq!(timeline.redo().unwrap(), true);
        assert_eq!(timeline.snapshot(), before_undo);
        assert_eq!(timeline.snapshot(), {
            let mut expected = after_b;
            expected.selected = Some(a);
            expected.playhead = r(12, 1);
            expected
        });

        timeline.undo().unwrap();
        assert_eq!(timeline.redo_len(), 1);
        timeline.select(a).unwrap();
        timeline.set_speed(r(2, 1)).unwrap();
        assert_eq!(timeline.redo_len(), 0);
        assert!(!timeline.can_redo());
        assert_eq!(timeline.redo().unwrap(), false);
        assert_eq!(timeline.segments().len(), 1);
        assert_eq!(timeline.segment(a).unwrap().speed, r(2, 1));
    }

    #[test]
    fn invalid_inputs_never_change_state_or_history() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(10, 1), r(1, 1))
            .unwrap();
        let b = timeline
            .append(source.clone(), r(0, 1), r(5, 1), r(1, 1))
            .unwrap();
        timeline.select(a).unwrap();
        timeline.seek(r(2, 1));

        assert_eq!(Rational::new(1, 0), Err(TimelineError::InvalidRational));
        assert_eq!(Rational::new(-1, 2), Err(TimelineError::InvalidRational));
        assert_eq!(Rational::new(1, -2), Err(TimelineError::InvalidRational));

        assert_error_no_change(&mut timeline, |t| {
            t.append(source.clone(), r(0, 1), r(5, 1), r(1, 20))
                .map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            t.append(source.clone(), r(0, 1), r(5, 1), r(1001, 100))
                .map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            t.append(source.clone(), r(5, 1), r(5, 1), r(1, 1))
                .map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            t.append(source.clone(), r(0, 1), r(11, 1), r(1, 1))
                .map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            let bad = Source {
                id: SourceId::next().unwrap(),
                name: "bad".into(),
                duration: r(0, 1),
                timing: SourceTiming::Cfr(r(30, 1)),
            };
            t.append(bad, r(0, 1), r(1, 1), r(1, 1)).map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            let bad = Source {
                id: SourceId::next().unwrap(),
                name: "bad-rate".into(),
                duration: r(5, 1),
                timing: SourceTiming::Cfr(r(0, 1)),
            };
            t.append(bad, r(0, 1), r(1, 1), r(1, 1)).map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            let bad = Source {
                id: SourceId::next().unwrap(),
                name: "vfr".into(),
                duration: r(5, 1),
                timing: SourceTiming::Vfr(Arc::from(Vec::<Rational>::new())),
            };
            t.append(bad, r(0, 1), r(1, 1), r(1, 1)).map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            let bad = Source {
                id: SourceId::next().unwrap(),
                name: "vfr".into(),
                duration: r(5, 1),
                timing: SourceTiming::Vfr(Arc::from(vec![r(1, 1), r(1, 1)])),
            };
            t.append(bad, r(0, 1), r(1, 1), r(1, 1)).map(|_| ())
        });
        assert_error_no_change(&mut timeline, |t| {
            let bad = Source {
                id: SourceId::next().unwrap(),
                name: "vfr".into(),
                duration: r(5, 1),
                timing: SourceTiming::Vfr(Arc::from(vec![r(5, 1)])),
            };
            t.append(bad, r(0, 1), r(1, 1), r(1, 1)).map(|_| ())
        });

        assert_error_no_change(&mut timeline, |t| t.select(SegmentId(999)));
        assert_error_no_change(&mut timeline, |t| t.set_speed(r(0, 1)));
        assert_error_no_change(&mut timeline, |t| {
            t.set_speed(r(1, 10).checked_sub(&r(1, 1000)).unwrap())
        });
        assert_error_no_change(&mut timeline, |t| t.set_speed(r(10001, 1000)));
        assert_error_no_change(&mut timeline, |t| {
            t.set_crop(Some(NormRect {
                x: -0.1,
                y: 0.0,
                w: 0.5,
                h: 0.5,
            }))
        });
        assert_error_no_change(&mut timeline, |t| {
            t.set_crop(Some(NormRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.5,
            }))
        });
        assert_error_no_change(&mut timeline, |t| {
            t.set_crop(Some(NormRect {
                x: 0.6,
                y: 0.0,
                w: 0.5,
                h: 0.5,
            }))
        });
        assert_error_no_change(&mut timeline, |t| {
            t.set_crop(Some(NormRect {
                x: f64::NAN,
                y: 0.0,
                w: 0.5,
                h: 0.5,
            }))
        });
        assert_error_no_change(&mut timeline, |t| {
            t.set_crop(Some(NormRect {
                x: 0.0,
                y: 0.0,
                w: 0.5,
                h: f64::INFINITY,
            }))
        });
        assert_error_no_change(&mut timeline, |t| {
            t.add_mosaic(NormRect {
                x: 0.0,
                y: 0.0,
                w: 0.5,
                h: 1.2,
            })
        });
        assert_error_no_change(&mut timeline, |t| {
            t.trim_to(a, r(0, 1), r(1, 5).checked_sub(&r(1, 100)).unwrap())
        });
        assert_error_no_change(&mut timeline, |t| t.trim_to(a, r(6, 1), r(5, 1)));
        assert_error_no_change(&mut timeline, |t| t.trim_to(a, r(0, 1), r(11, 1)));
        assert_error_no_change(&mut timeline, |t| {
            t.trim_to(SegmentId(999), r(0, 1), r(5, 1))
        });
        assert_error_no_change(&mut timeline, |t| {
            t.trim_drag(SegmentId(999), TrimSide::In, r(1, 1))
        });
        assert_error_no_change(&mut timeline, |t| t.move_segment(a, 99));
        assert_error_no_change(&mut timeline, |t| t.reorder_segment(SegmentId(999), 0));

        timeline.select(b).unwrap();
        timeline.seek(r(11, 1)); // b 段内部但选中的是 a，留作 split 校验对照
        timeline.select(a).unwrap();
        assert_error_no_change(&mut timeline, |t| t.split().map(|_| ()));

        // 事务边界错误不改状态。
        let snapshot = timeline.snapshot();
        let undo_len = timeline.undo_len();
        assert_eq!(timeline.end_edit(), Err(TimelineError::NoEditInProgress));
        timeline.begin_edit().unwrap();
        assert_eq!(timeline.begin_edit(), Err(TimelineError::EditInProgress));
        assert_eq!(timeline.undo(), Err(TimelineError::EditInProgress));
        assert_eq!(timeline.redo(), Err(TimelineError::EditInProgress));
        assert!(timeline.set_speed(r(99, 1)).is_err());
        assert_eq!(timeline.snapshot(), snapshot);
        assert_eq!(timeline.end_edit().unwrap(), false);
        assert_eq!(timeline.undo_len(), undo_len);
        assert_eq!(timeline.snapshot(), snapshot);
        assert_eq!(timeline.end_edit(), Err(TimelineError::NoEditInProgress));
    }

    #[test]
    fn non_integer_rates_share_exact_rational_clocks() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let a = timeline
            .append(source.clone(), r(0, 1), r(1, 1), r(3, 7))
            .unwrap();
        let b = timeline.append(source, r(0, 1), r(1, 1), r(7, 3)).unwrap();
        assert_eq!(timeline.spans()[0].end, r(7, 3));
        assert_eq!(timeline.spans()[1].start, r(7, 3));
        assert_eq!(timeline.spans()[1].end, r(58, 21));
        assert_eq!(timeline.total(), r(58, 21));

        assert_eq!(timeline.frame_count(FrameRate::Fps30).unwrap(), 83);
        assert_eq!(timeline.frame_count(FrameRate::Fps60).unwrap(), 166);
        assert_eq!(timeline.sample_count().unwrap(), 132_572);
        assert_eq!(timeline.frame_at(&r(7, 3), FrameRate::Fps30).unwrap(), 70);
        assert_eq!(timeline.sample_at(&r(7, 3)).unwrap(), 112_000);
        assert_eq!(
            timeline
                .locate_frame(70, FrameRate::Fps30)
                .unwrap()
                .segment
                .id,
            b
        );
        assert_eq!(timeline.locate_sample(112_000).unwrap().segment.id, b);
        assert_eq!(timeline.locate_sample(111_999).unwrap().segment.id, a);
        assert_eq!(Timeline::frame_time(70, FrameRate::Fps30), r(7, 3));
        assert_eq!(Timeline::sample_time(112_000), r(7, 3));
    }

    #[test]
    fn source_identity_is_separate_from_label_and_survives_edits() {
        let a = cfr_source(10);
        let b = cfr_source(10);
        assert_eq!(a.name, b.name);
        assert_ne!(a.id, b.id);

        let vfr = Source::vfr(a.name.clone(), r(5, 1), vec![r(0, 1), r(1, 1)]).unwrap();
        assert_ne!(vfr.id(), a.id());
        assert_ne!(vfr.id(), b.id());

        let mut timeline = Timeline::new();
        let left = timeline
            .append(a.clone(), r(0, 1), r(10, 1), r(1, 1))
            .unwrap();
        timeline.seek(r(4, 1));
        let right = timeline.split().unwrap();
        let left_source = timeline.segment(left).unwrap().source.clone();
        let right_source = timeline.segment(right).unwrap().source.clone();
        assert_eq!(left_source.id, a.id);
        assert_eq!(right_source.id, a.id);
        assert_eq!(left_source.name, a.name);
        assert_ne!(left_source.id, b.id);

        timeline.undo().unwrap();
        assert_eq!(timeline.segments().len(), 1);
        assert_eq!(timeline.segments()[0].source.id, a.id);
        timeline.redo().unwrap();
        assert_eq!(timeline.segments().len(), 2);
        assert!(timeline
            .segments()
            .iter()
            .all(|segment| segment.source.id == a.id));
        // 同一素材再追加一段，复制出的源身份保持一致；同名异源仍是不同 ID。
        timeline.append(a, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        assert!(timeline
            .segments()
            .iter()
            .all(|segment| segment.source.id == left_source.id));
        let other = timeline
            .append(
                Source::cfr("源.mp4", r(10, 1), FrameRate::Fps30).unwrap(),
                r(0, 1),
                r(1, 1),
                r(1, 1),
            )
            .unwrap();
        assert_ne!(timeline.segment(other).unwrap().source.id, left_source.id);
    }

    #[test]
    fn vfr_source_frames_follow_source_pts_not_a_fixed_grid() {
        let pts = vec![
            r(0, 1),
            r(1, 10),
            r(1, 5),
            r(1, 2),
            r(3, 4),
            r(2, 1),
            r(5, 1),
        ];
        let source = Source::vfr("vfr.mp4", r(10, 1), pts.clone()).unwrap();
        assert_eq!(source.frame_count().unwrap(), 7);
        assert_eq!(source.frame_time(2), Some(r(1, 5)));

        assert_eq!(source.frame_index(&r(0, 1)), Some(0));
        assert_eq!(source.frame_index(&r(1, 20)), Some(0));
        assert_eq!(source.frame_index(&r(1, 10)), Some(1));
        assert_eq!(source.frame_index(&r(2, 5)), Some(2));
        assert_eq!(source.frame_index(&r(1, 2)), Some(3));
        assert_eq!(source.frame_index(&r(1999, 1000)), Some(4));
        assert_eq!(source.frame_index(&r(2, 1)), Some(5));
        assert_eq!(source.frame_index(&r(99, 10)), Some(6));
        assert_eq!(source.frame_index(&r(10, 1)), None);

        let mut timeline = Timeline::new();
        let id = timeline.append(source, r(0, 1), r(10, 1), r(2, 1)).unwrap();
        let located = timeline.locate(&r(1, 4)).unwrap(); // 源 0.5s -> 第 3 帧
        assert_eq!(located.segment.id, id);
        assert_eq!(located.source_time, r(1, 2));
        assert_eq!(located.source_frame_index(), Some(3));
        let located = timeline.locate(&r(1, 10)).unwrap(); // 源 0.2s -> 第 2 帧
        assert_eq!(located.source_time, r(1, 5));
        assert_eq!(located.source_frame_index(), Some(2));
    }

    #[test]
    fn thousand_heterogeneous_segments_keep_exact_boundaries_and_absolute_clocks() {
        let mut timeline = Timeline::new();
        let source = Source::cfr("千段.mp4", r(10, 1), FrameRate::Fps30).unwrap();
        let speeds: Vec<Rational> = (0..1000).map(|i| r(100 + 9 * i as i128, 1000)).collect();
        let mut expected_total = r(0, 1);
        timeline.begin_edit().unwrap();
        for (i, speed) in speeds.iter().enumerate() {
            let duration = r(1, 1).checked_div(speed).unwrap();
            expected_total = expected_total.checked_add(&duration).unwrap();
            let id = timeline
                .append(source.clone(), r(0, 1), r(1, 1), speed.clone())
                .unwrap();
            assert_eq!(id, SegmentId(i as u64 + 1));
        }
        assert_eq!(timeline.end_edit().unwrap(), true);
        assert_eq!(timeline.undo_len(), 1);
        assert_eq!(timeline.segments().len(), 1000);
        assert_eq!(timeline.spans().len(), 1000);
        assert_eq!(timeline.total(), expected_total);

        for (i, speed) in speeds.iter().enumerate() {
            let span = &timeline.spans()[i];
            assert_eq!(span.id, SegmentId(i as u64 + 1));
            assert_eq!(
                span.start,
                if i == 0 {
                    r(0, 1)
                } else {
                    timeline.spans()[i - 1].end.clone()
                }
            );
            let duration = r(1, 1).checked_div(speed).unwrap();
            assert_eq!(span.start.checked_add(&duration).unwrap(), span.end);
        }

        for &i in &[0usize, 1, 2, 10, 250, 500, 750, 998, 999] {
            let span = &timeline.spans()[i];
            let located = timeline.locate(&span.start).unwrap();
            assert_eq!(located.index, i);
            assert_eq!(located.segment.id, span.id);
            assert_eq!(located.source_time, r(0, 1));
            if i + 1 < 1000 {
                assert_eq!(
                    timeline
                        .locate(&timeline.spans()[i + 1].start)
                        .unwrap()
                        .index,
                    i + 1
                );
            }
            let duration = r(1, 1).checked_div(&speeds[i]).unwrap();
            let half = duration.checked_div(&r(2, 1)).unwrap();
            let mid = span.start.checked_add(&half).unwrap();
            let located = timeline.locate(&mid).unwrap();
            assert_eq!(located.index, i);
            let delta = mid.checked_sub(&span.start).unwrap();
            assert_eq!(located.source_time, delta.checked_mul(&speeds[i]).unwrap());
        }
        assert!(timeline.locate(&timeline.total()).is_none());

        let total = timeline.total();
        let frames30 = total.checked_mul(&r(30, 1)).unwrap().ceil_u64().unwrap();
        let frames60 = total.checked_mul(&r(60, 1)).unwrap().ceil_u64().unwrap();
        let samples = total.checked_mul(&r(48000, 1)).unwrap().ceil_u64().unwrap();
        assert_eq!(timeline.frame_count(FrameRate::Fps30).unwrap(), frames30);
        assert_eq!(timeline.frame_count(FrameRate::Fps60).unwrap(), frames60);
        assert_eq!(timeline.sample_count().unwrap(), samples);

        let probes = [
            r(0, 1),
            r(1, 1),
            r(2, 1),
            timeline.spans()[500].start.clone(),
            total.checked_sub(&r(1, 1000)).unwrap(),
        ];
        let mut last_frame30 = 0u64;
        let mut last_frame60 = 0u64;
        let mut last_sample = 0u64;
        for time in &probes {
            let f30 = timeline.frame_at(time, FrameRate::Fps30).unwrap();
            let f60 = timeline.frame_at(time, FrameRate::Fps60).unwrap();
            let sample = timeline.sample_at(time).unwrap();
            assert!(f30 >= last_frame30);
            assert!(f60 >= last_frame60);
            assert!(sample >= last_sample);
            assert!(Timeline::frame_time(f30, FrameRate::Fps30) <= *time);
            assert!(*time < Timeline::frame_time(f30 + 1, FrameRate::Fps30));
            assert!(Timeline::frame_time(f60, FrameRate::Fps60) <= *time);
            assert!(*time < Timeline::frame_time(f60 + 1, FrameRate::Fps60));
            assert!(Timeline::sample_time(sample) <= *time);
            assert!(*time < Timeline::sample_time(sample + 1));
            last_frame30 = f30;
            last_frame60 = f60;
            last_sample = sample;
        }
        assert!(last_frame30 > 0 && last_frame60 > last_frame30 && last_sample > 0);
    }

    #[test]
    fn source_cfr_rates_support_exact_positives_and_frame_time_bounds() {
        let ntsc = Source::cfr("ntsc.mp4", r(10, 1), r(30_000, 1001)).unwrap();
        assert_eq!(ntsc.timing, SourceTiming::Cfr(r(30_000, 1001)));
        assert_eq!(ntsc.frame_count().unwrap(), 300);
        assert_eq!(ntsc.frame_time(0), Some(r(0, 1)));
        assert_eq!(ntsc.frame_time(1), Some(r(1001, 30_000)));
        assert_eq!(ntsc.frame_time(299), Some(r(299_299, 30_000)));
        assert_eq!(ntsc.frame_time(300), None);
        assert_eq!(ntsc.frame_index(&r(1001, 30_000)), Some(1));
        assert_eq!(ntsc.frame_index(&r(999, 30_000)), Some(0));
        assert_eq!(ntsc.frame_index(&r(10, 1)), None);

        let s24 = Source::cfr("24.mp4", r(1, 1), r(24, 1)).unwrap();
        assert_eq!(s24.frame_count().unwrap(), 24);
        assert_eq!(s24.frame_time(2), Some(r(1, 12)));
        assert_eq!(s24.frame_time(24), None);
        assert_eq!(s24.frame_index(&r(1, 24)), Some(1));
        let s25 = Source::cfr("25.mp4", r(1, 1), r(25, 1)).unwrap();
        assert_eq!(s25.frame_count().unwrap(), 25);
        assert_eq!(s25.frame_time(24), Some(r(24, 25)));
        assert_eq!(s25.frame_time(25), None);
        assert_eq!(s25.frame_index(&r(24, 25)), Some(24));

        let short = Source::cfr("0.05s.mp4", r(1, 20), FrameRate::Fps30).unwrap();
        assert_eq!(short.timing, SourceTiming::Cfr(r(30, 1)));
        assert_eq!(short.frame_count().unwrap(), 2);
        assert_eq!(short.frame_time(0), Some(r(0, 1)));
        assert_eq!(short.frame_time(1), Some(r(1, 30)));
        assert_eq!(short.frame_time(2), None);
        assert_eq!(short.frame_time(usize::MAX), None);
        assert_eq!(
            Source::cfr("zero.mp4", r(1, 1), r(0, 1)).unwrap_err(),
            TimelineError::InvalidSource
        );

        // 输出绝对时钟仍独立使用 30/60，不受源 24/25/NTSC 帧率影响。
        let mut timeline = Timeline::new();
        let id = timeline.append(s24, r(0, 1), r(1, 1), r(1, 1)).unwrap();
        assert_eq!(
            timeline.segment(id).unwrap().source.frame_count().unwrap(),
            24
        );
        assert_eq!(
            timeline.locate(&r(1, 30)).unwrap().source_frame_index(),
            Some(0)
        );
        assert_eq!(
            timeline.locate(&r(1, 20)).unwrap().source_frame_index(),
            Some(1)
        );
        assert_eq!(timeline.frame_at(&r(1, 2), FrameRate::Fps30).unwrap(), 15);
        assert_eq!(timeline.frame_at(&r(1, 2), FrameRate::Fps60).unwrap(), 30);
    }

    #[test]
    fn vfr_leading_gap_has_no_frame_before_first_pts() {
        let source = Source::vfr("delay.mp4", r(2, 1), vec![r(1, 5), r(2, 5), r(3, 5)]).unwrap();
        assert_eq!(source.frame_count().unwrap(), 3);
        assert_eq!(source.frame_time(0), Some(r(1, 5)));
        assert_eq!(source.frame_time(2), Some(r(3, 5)));
        assert_eq!(source.frame_time(3), None);
        assert_eq!(source.frame_index(&r(0, 1)), None);
        assert_eq!(source.frame_index(&r(1, 10)), None);
        assert_eq!(source.frame_index(&r(19, 100)), None);
        assert_eq!(source.frame_index(&r(1, 5)), Some(0));
        assert_eq!(source.frame_index(&r(3, 10)), Some(0));
        assert_eq!(source.frame_index(&r(2, 5)), Some(1));
        assert_eq!(source.frame_index(&r(7, 10)), Some(2));
        assert_eq!(source.frame_index(&r(2, 1)), None);

        let mut timeline = Timeline::new();
        let id = timeline.append(source, r(0, 1), r(2, 1), r(1, 1)).unwrap();
        let gap = timeline.locate(&r(3, 20)).unwrap(); // 0.15s 音画时间仍在，但首 PTS 0.2s 前无帧
        assert_eq!(gap.segment.id, id);
        assert_eq!(gap.source_time, r(3, 20));
        assert_eq!(gap.source_frame_index(), None);
        let first = timeline.locate(&r(1, 5)).unwrap();
        assert_eq!(first.source_time, r(1, 5));
        assert_eq!(first.source_frame_index(), Some(0));
        assert_eq!(
            timeline.locate(&r(1, 4)).unwrap().source_frame_index(),
            Some(0)
        );
    }

    #[test]
    fn trim_drag_and_trim_to_share_min_0_2s_validation() {
        let mut timeline = Timeline::new();
        let source = cfr_source(10);
        let id = timeline
            .append(source, r(1, 20), r(1, 10), r(1, 1))
            .unwrap(); // [0.05, 0.10) 仅 0.05s
        let snapshot = timeline.snapshot();
        let undo_len = timeline.undo_len();
        let redo_len = timeline.redo_len();
        assert_eq!(
            timeline.trim_drag(id, TrimSide::In, r(1, 100)),
            Err(TimelineError::TrimTooShort)
        );
        assert_eq!(timeline.snapshot(), snapshot);
        assert_eq!(timeline.undo_len(), undo_len);
        assert_eq!(timeline.redo_len(), redo_len);
        assert_eq!(
            timeline.trim_to(id, r(0, 1), r(1, 10)),
            Err(TimelineError::TrimTooShort)
        );
        assert_eq!(timeline.snapshot(), snapshot);
        assert_eq!(timeline.undo_len(), undo_len);
        assert_eq!(timeline.redo_len(), redo_len);

        // 源总长不足 0.2s 时，出点候选 [0.02, 0.15) 仅 0.13s，同样拒绝且不留历史。
        let short_source = Source::cfr("短.mp4", r(3, 20), FrameRate::Fps30).unwrap();
        let short_id = timeline
            .append(short_source, r(1, 50), r(1, 10), r(1, 1))
            .unwrap();
        let snapshot = timeline.snapshot();
        let undo_len = timeline.undo_len();
        let redo_len = timeline.redo_len();
        assert_eq!(
            timeline.trim_drag(short_id, TrimSide::Out, r(0, 1)),
            Err(TimelineError::TrimTooShort)
        );
        assert_eq!(timeline.snapshot(), snapshot);
        assert_eq!(timeline.undo_len(), undo_len);
        assert_eq!(timeline.redo_len(), redo_len);

        // 合法候选恰好 0.2s 仍可通过拖剪落下，并只记一次历史。
        timeline.trim_drag(id, TrimSide::Out, r(0, 1)).unwrap();
        assert_eq!(
            timeline.segment(id).unwrap().trim_duration().unwrap(),
            r(1, 5)
        );
        assert_eq!(timeline.undo_len(), undo_len + 1);
    }

    #[test]
    fn memory_18000_pts_80_steps_is_bounded() {
        if std::env::var_os(MEM_CHILD_ENV).is_some() {
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .args([
                "--test-threads=1",
                "--nocapture",
                "memory_18000_pts_80_steps_child",
            ])
            .env(MEM_CHILD_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child failed: {}\n{}{}",
            output.status,
            stdout,
            stderr
        );
        assert!(
            stdout.contains("18000 PTS 80 steps:"),
            "child output: {stdout}{stderr}"
        );
        print!("{stdout}");
    }

    #[test]
    fn memory_18000_pts_80_steps_child() {
        if std::env::var_os(MEM_CHILD_ENV).is_none() {
            return;
        }
        let mut timeline = Timeline::new();
        let pts: Vec<Rational> = (0..18_000).map(|i| r(i as i128, 1800)).collect();
        let source = Source::vfr("18000.mp4", r(10, 1), pts).unwrap();
        let expected_ptr = vfr_pts_ptr(&source);
        let id = timeline.append(source, r(0, 1), r(10, 1), r(1, 1)).unwrap();
        timeline.select(id).unwrap();

        let live_before = test_alloc::live_bytes();
        test_alloc::reset_peak();
        for i in 0..80 {
            let speed = if i % 2 == 0 { r(2, 1) } else { r(1, 1) };
            timeline.set_speed(speed).unwrap();
        }
        let live_after = test_alloc::live_bytes();
        let live_delta = live_after - live_before;
        let peak_delta = test_alloc::peak_bytes() - live_before;
        let naive = 80 * 18_000 * std::mem::size_of::<Rational>() as isize;
        println!(
            "18000 PTS 80 steps: live_delta={live_delta} peak_delta={peak_delta} naive_deep_clone={naive} bytes"
        );
        assert!(live_delta >= 0);
        assert!(live_delta < 256 * 1024, "live delta too high: {live_delta}");
        assert!(peak_delta < 256 * 1024, "peak delta too high: {peak_delta}");
        assert!(
            live_delta < naive / 100,
            "PTS appears deep-cloned: {live_delta} vs {naive}"
        );

        let mut copies = 0usize;
        for segment in timeline.segments() {
            assert!(std::ptr::eq(vfr_pts_ptr(&segment.source), expected_ptr));
            copies += 1;
        }
        for snapshot in &timeline.undo_stack {
            for segment in &snapshot.segments {
                assert!(std::ptr::eq(vfr_pts_ptr(&segment.source), expected_ptr));
                copies += 1;
            }
        }
        for snapshot in &timeline.redo_stack {
            for segment in &snapshot.segments {
                assert!(std::ptr::eq(vfr_pts_ptr(&segment.source), expected_ptr));
                copies += 1;
            }
        }
        assert_eq!(copies, 81); // 当前 1 段 + 80 步撤销快照
        assert_eq!(
            Arc::strong_count(vfr_pts(&timeline.segments()[0].source)),
            copies
        );
    }

    #[test]
    fn split_with_216000_pts_shares_pts_across_history() {
        let pts: Vec<Rational> = (0..216_000).map(|i| r(i as i128, 48_000)).collect();
        let source = Source::vfr("216000.mp4", r(5, 1), pts).unwrap();
        let expected_ptr = vfr_pts_ptr(&source);
        let expected_len = vfr_pts(&source).len();
        assert_eq!(expected_len, 216_000);
        let mut timeline = Timeline::new();
        let left = timeline.append(source, r(0, 1), r(5, 1), r(1, 1)).unwrap();
        timeline.seek(r(5, 2));
        let right = timeline.split().unwrap();
        assert_ne!(left, right);
        assert_eq!(timeline.segments().len(), 2);

        let count_shared = |timeline: &Timeline| -> usize {
            let mut copies = 0usize;
            let mut check = |source: &Source| {
                assert!(std::ptr::eq(vfr_pts_ptr(source), expected_ptr));
                assert_eq!(vfr_pts(source).len(), expected_len);
                copies += 1;
            };
            for segment in timeline.segments() {
                check(&segment.source);
            }
            for snapshot in &timeline.undo_stack {
                for segment in &snapshot.segments {
                    check(&segment.source);
                }
            }
            for snapshot in &timeline.redo_stack {
                for segment in &snapshot.segments {
                    check(&segment.source);
                }
            }
            copies
        };

        let copies = count_shared(&timeline);
        assert_eq!(copies, 3); // 当前左右两段 + 分割前快照一段
        assert_eq!(
            Arc::strong_count(vfr_pts(&timeline.segments()[0].source)),
            copies
        );
        let unique_bytes = expected_len * std::mem::size_of::<Rational>();
        println!(
            "216000 PTS split/history: unique_pts_bytes={unique_bytes} shared_source_copies={copies} naive_if_copied={}",
            unique_bytes * copies
        );
        assert!(unique_bytes > 10_000_000);

        timeline.undo().unwrap();
        assert_eq!(timeline.segments().len(), 1);
        let copies = count_shared(&timeline);
        assert_eq!(copies, 3);
        assert_eq!(
            Arc::strong_count(vfr_pts(&timeline.segments()[0].source)),
            copies
        );
        timeline.redo().unwrap();
        assert_eq!(timeline.segments().len(), 2);
        let copies = count_shared(&timeline);
        assert_eq!(copies, 3);
        assert_eq!(
            Arc::strong_count(vfr_pts(&timeline.segments()[0].source)),
            copies
        );
    }
}
