//! Premultiplied BGRA compositing into a 32-bit pixel buffer.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    /// This rectangle cut to a `bw` x `bh` buffer, or None when nothing is left.
    pub fn clip(self, bw: u32, bh: u32) -> Option<Rect> {
        let x0 = self.x.max(0);
        let y0 = self.y.max(0);
        let x1 = (self.x + self.w).min(bw as i32);
        let y1 = (self.y + self.h).min(bh as i32);
        (x1 > x0 && y1 > y0).then(|| Rect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }
}

/// Sets the pixels of `r` to transparent black.
pub fn clear(dst: &mut [u8], bw: u32, bh: u32, r: Rect) {
    let Some(r) = r.clip(bw, bh) else { return };
    let stride = bw as usize * 4;
    for row in r.y..r.y + r.h {
        let start = row as usize * stride + r.x as usize * 4;
        dst[start..start + r.w as usize * 4].fill(0);
    }
}

#[inline(always)]
fn mul(c: u32, a: u32) -> u32 {
    // c * a / 255, rounded.
    let t = c * a + 128;
    (t + (t >> 8)) >> 8
}

/// Draws `src` (`sw` x `sh`) at `(x, y)` over `dst` at `alpha` (0-255).
pub fn over(
    dst: &mut [u8],
    bw: u32,
    bh: u32,
    src: &[u8],
    sw: u32,
    sh: u32,
    x: i32,
    y: i32,
    alpha: u32,
) {
    let Some(r) = (Rect {
        x,
        y,
        w: sw as i32,
        h: sh as i32,
    })
    .clip(bw, bh) else {
        return;
    };
    if alpha == 0 {
        return;
    }
    let dstride = bw as usize * 4;
    let sstride = sw as usize * 4;
    for row in 0..r.h {
        let sy = (r.y - y + row) as usize;
        let sx = (r.x - x) as usize;
        let s = &src[sy * sstride + sx * 4..sy * sstride + (sx + r.w as usize) * 4];
        let d0 = (r.y + row) as usize * dstride + r.x as usize * 4;
        let d = &mut dst[d0..d0 + r.w as usize * 4];
        for (sp, dp) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
            let sa = sp[3] as u32;
            if sa == 0 {
                continue;
            }
            if alpha == 255 && sa == 255 {
                dp.copy_from_slice(sp);
                continue;
            }
            let a = if alpha == 255 { sa } else { mul(sa, alpha) };
            let inv = 255 - a;
            for i in 0..4 {
                let sc = if alpha == 255 {
                    sp[i] as u32
                } else {
                    mul(sp[i] as u32, alpha)
                };
                dp[i] = (sc + mul(dp[i] as u32, inv)).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_copy_and_half_alpha() {
        let mut dst = vec![0u8; 2 * 1 * 4];
        let src = [10, 20, 30, 255, 0, 0, 0, 0];
        over(&mut dst, 2, 1, &src, 2, 1, 0, 0, 255);
        assert_eq!(&dst[..4], &[10, 20, 30, 255]);
        assert_eq!(&dst[4..], &[0, 0, 0, 0]);
        let mut dst = vec![0u8; 4];
        over(&mut dst, 1, 1, &[200, 200, 200, 255], 1, 1, 0, 0, 128);
        assert_eq!(dst, vec![100, 100, 100, 128]);
    }

    #[test]
    fn clipping() {
        let mut dst = vec![0u8; 4 * 4];
        let src = vec![255u8; 3 * 3 * 4];
        over(&mut dst, 2, 2, &src, 3, 3, -1, -1, 255);
        assert!(dst.iter().all(|&b| b == 255));
        assert_eq!(
            Rect {
                x: 5,
                y: 5,
                w: 2,
                h: 2
            }
            .clip(4, 4),
            None
        );
    }
}
