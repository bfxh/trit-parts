//! `TPM1` 部署包：只装推理要用的东西（`q/scale/γ/β/bias`），不含 Adam/latent/RNG。
//!
//! 与训练存档 `TPNT3` 的区别：**体积小一个量级**（约 1.1 MB vs 7.5 MB）、只读、跨平台可直接加载。
//! 布局：`magic(8) | 版本(u32) | 层数(u32) | 每层{cin,cout,kk,relu,convt,n} | q[i8×n] |
//! scale/gamma/beta/bias[f32×cout]`。

use std::path::Path;

/// 部署包层数上限（防止 `Vec::with_capacity(n)` 被恶意 `n` 打爆）。
const MAX_LAYERS: usize = 1024;
/// 单层输出通道上限；真实模型远小于此，仅作拒绝巨型声明用。
const MAX_COUT: u32 = 65_536;

/// 一层部署参数。
#[derive(Clone)]
pub struct TpmLayer {
    pub q: Vec<i8>,
    pub scale: Vec<f32>,
    pub gamma: Vec<f32>,
    pub beta: Vec<f32>,
    pub bias: Vec<f32>,
    pub cin: u32,
    pub cout: u32,
    pub kk: u32,
    pub relu: bool,
    pub convt: bool,
}

impl TpmLayer {
    /// 有效权重 `E = q·scale`（布局与原模型一致）。
    pub fn effective(&self) -> Vec<f32> {
        let slots = self.cout as usize;
        self.q
            .iter()
            .enumerate()
            .map(|(wi, &qi)| qi as f32 * self.scale[wi % slots])
            .collect()
    }
}

pub struct TpmModel {
    pub layers: Vec<TpmLayer>,
}

impl TpmModel {
    /// 转成设备无关表示（`RefCpu` 用）。
    pub fn to_tri(&self) -> crate::model::TriModel {
        crate::model::TriModel {
            layers: self
                .layers
                .iter()
                .map(|l| crate::model::LayerW {
                    e: l.effective(),
                    bias: l.bias.clone(),
                    gamma: l.gamma.clone(),
                    beta: l.beta.clone(),
                    cin: l.cin,
                    cout: l.cout,
                    kk: l.kk,
                    relu: l.relu,
                    convt: l.convt,
                })
                .collect(),
        }
    }

    /// 把最后一层（head）裁到 `cout` 个通道（多出来的空转通道会拖慢推理，也容易踩跨步 bug）。
    pub fn truncate_head(&self, cout: u32) -> TpmModel {
        let mut layers = self.layers.clone();
        let old = layers.len() - 1;
        let l = &layers[old];
        let (cin, kk, old_cout) = (l.cin as usize, l.kk as usize, l.cout as usize);
        let new_cout = cout as usize;
        if new_cout >= old_cout {
            return TpmModel { layers };
        }
        let wb_n = kk * kk * cin;
        let mut q = vec![0i8; wb_n * new_cout];
        for wb in 0..wb_n {
            for oc in 0..new_cout {
                q[wb * new_cout + oc] = l.q[wb * old_cout + oc];
            }
        }
        layers[old] = TpmLayer {
            q,
            scale: l.scale[..new_cout].to_vec(),
            gamma: l.gamma[..new_cout].to_vec(),
            beta: l.beta[..new_cout].to_vec(),
            bias: l.bias[..new_cout].to_vec(),
            cin: l.cin,
            cout,
            kk: l.kk,
            relu: l.relu,
            convt: l.convt,
        };
        TpmModel { layers }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut b = Vec::new();
        b.extend_from_slice(b"TPM1\0\0\0\0");
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&(self.layers.len() as u32).to_le_bytes());
        for l in &self.layers {
            for v in [
                l.cin,
                l.cout,
                l.kk,
                l.relu as u32,
                l.convt as u32,
                l.q.len() as u32,
            ] {
                b.extend_from_slice(&v.to_le_bytes());
            }
            for &q in &l.q {
                b.push(q as u8);
            }
            for arr in [&l.scale, &l.gamma, &l.beta, &l.bias] {
                for v in arr {
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, b)?;
        std::fs::rename(&tmp, path)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if b.len() < 16 || &b[0..8] != b"TPM1\0\0\0\0" {
            return Err("不是 TPM1 部署包".into());
        }
        let mut at = 8usize;
        let ver = take_u32(&b, &mut at)?;
        if ver != 1 {
            return Err(format!("TPM1 版本 {ver} 未支持"));
        }
        let n = take_u32(&b, &mut at)? as usize;
        if n > MAX_LAYERS {
            return Err(format!("TPM1 层数 {n} 超过上限 {MAX_LAYERS}"));
        }
        let mut layers = Vec::new();
        layers
            .try_reserve_exact(n)
            .map_err(|_| format!("TPM1 层数 {n} 无法分配"))?;
        for _ in 0..n {
            let cin = take_u32(&b, &mut at)?;
            let cout = take_u32(&b, &mut at)?;
            let kk = take_u32(&b, &mut at)?;
            let relu = take_u32(&b, &mut at)? != 0;
            let convt = take_u32(&b, &mut at)? != 0;
            let nw = take_u32(&b, &mut at)? as usize;
            if cout == 0 || cout > MAX_COUT {
                return Err(format!("TPM1 cout={cout} 非法（上限 {MAX_COUT}）"));
            }
            let qs = b.get(at..at + nw).ok_or("TPM1 截断（q）")?;
            let q: Vec<i8> = qs.iter().map(|&v| v as i8).collect();
            at += nw;
            // scale/gamma/beta/bias 各 `cout` 个 f32：先核剩余长度，再分配。
            let slots = cout as usize;
            let need = slots
                .checked_mul(4)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| format!("TPM1 cout={cout} 尺寸溢出"))?;
            if b.len().saturating_sub(at) < need {
                return Err(format!(
                    "TPM1 截断：cout={cout} 需要 {need} 字节 scale/γ/β/bias，剩余 {}",
                    b.len().saturating_sub(at)
                ));
            }
            let take_f = |count: usize, b: &[u8], at: &mut usize| -> Result<Vec<f32>, String> {
                let nbytes = count
                    .checked_mul(4)
                    .ok_or_else(|| "TPM1 f32 计数溢出".to_string())?;
                if b.len().saturating_sub(*at) < nbytes {
                    return Err("TPM1 截断（f32）".into());
                }
                let mut v = Vec::with_capacity(count);
                for _ in 0..count {
                    v.push(f32::from_bits(take_u32(b, at)?));
                }
                Ok(v)
            };
            let scale = take_f(slots, &b, &mut at)?;
            let gamma = take_f(slots, &b, &mut at)?;
            let beta = take_f(slots, &b, &mut at)?;
            let bias = take_f(slots, &b, &mut at)?;
            layers.push(TpmLayer {
                q,
                scale,
                gamma,
                beta,
                bias,
                cin,
                cout,
                kk,
                relu,
                convt,
            });
        }
        Ok(Self { layers })
    }
}

/// 从训练态（`Net`）导出。放在这里而不是 `net.rs`，是为了让 `TPM1` 的格式与训练态解耦。
#[cfg(feature = "gpu")]
pub fn from_net(net: &crate::net::Net) -> TpmModel {
    TpmModel {
        layers: net
            .layers
            .iter()
            .map(|l| TpmLayer {
                q: l.q.iter().map(|&v| v as i8).collect(),
                scale: l.scale.clone(),
                gamma: l.gamma.clone(),
                beta: l.beta.clone(),
                bias: l.bias.clone(),
                cin: l.cin,
                cout: l.cout,
                kk: l.kk,
                relu: l.relu,
                convt: l.convt,
            })
            .collect(),
    }
}

fn take_u32(b: &[u8], at: &mut usize) -> Result<u32, String> {
    let s = b.get(*at..*at + 4).ok_or("TPM1 截断")?;
    *at += 4;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tpm_roundtrip() {
        let m = TpmModel {
            layers: vec![TpmLayer {
                q: vec![1, 0, -1, 1],
                scale: vec![0.5, 0.25],
                gamma: vec![1.0, 1.0],
                beta: vec![0.0, 0.0],
                bias: vec![0.1, -0.2],
                cin: 2,
                cout: 2,
                kk: 1,
                relu: true,
                convt: false,
            }],
        };
        let dir = std::env::temp_dir().join("trit-parts-tpm");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.tpm");
        m.save(&p).unwrap();
        let back = TpmModel::load(&p).unwrap();
        assert_eq!(back.layers.len(), 1);
        assert_eq!(back.layers[0].q, vec![1, 0, -1, 1]);
        assert_eq!(back.layers[0].effective(), m.layers[0].effective());
        std::fs::remove_file(&p).ok();
    }

    /// #5：40 字节 `bad.tpm`，`cout=0xFFFFFFFF`，不得按声明尺寸分配。
    #[test]
    fn tpm_rejects_huge_cout_without_alloc() {
        // magic TPM1\0\0\0\0 | ver=1 | n=1 | cin=1 | cout=0xFFFFFFFF | kk=1 | relu=0 | convt=0 | nw=0
        let bad: [u8; 40] = [
            0x54, 0x50, 0x4d, 0x31, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let dir = std::env::temp_dir().join("trit-parts-tpm");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("bad.tpm");
        std::fs::write(&p, bad).unwrap();
        let err = match TpmModel::load(&p) {
            Ok(_) => panic!("huge cout must be rejected"),
            Err(e) => e,
        };
        assert!(
            err.contains("cout") || err.contains("截断") || err.contains("上限"),
            "unexpected error: {err}"
        );
        std::fs::remove_file(&p).ok();
    }
}
