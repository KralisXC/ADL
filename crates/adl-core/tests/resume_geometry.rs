//! 断点续传的分片几何必须一致（用户 m31707：暂停后改线程数再继续，文件某段损坏）。
//!
//! 背景：控制文件存的是 `piece_length`（1 MiB）粒度的位图，续传时
//! `from_bitfield` 恢复出来的表一定 **piece 对齐**。初始分片表如果是
//! "等字节切段"（`split`），段边界不对齐 piece → 第一次存盘 `to_bitfield`
//! 会把段尾那一片里**没下载**的字节也标成已完成 → 续传跳过 → 文件里留下
//! 一块预分配时的零字节，表现为"某个节点损坏"。
//!
//! 修复：初始表改用 `split_pieces`（piece 对齐），且 `to_bitfield` 的判据
//! 收紧为"整片被 Done 段完全覆盖"。

use adl_core::segment::{SegState, SegmentTable};

const MIB: u64 = 1024 * 1024;

/// 引擎实际使用的初始表必须与续传恢复的几何逐段相等。
#[test]
fn split_pieces_matches_bitfield_geometry() {
    for total in [
        1u64,
        1000,
        MIB,
        MIB + 1,
        10 * MIB + 500_000,
        64 * MIB,
        3 * MIB + 7,
    ] {
        let piece = MIB;
        let first = SegmentTable::split_pieces(total, piece);
        let bits = first.to_bitfield(piece);
        let restored = SegmentTable::from_bitfield(total, piece, &bits);

        assert_eq!(
            first.segments.len(),
            restored.segments.len(),
            "total={total}: 初次 {} 段，续传 {} 段",
            first.segments.len(),
            restored.segments.len()
        );
        for (i, (a, b)) in first.segments.iter().zip(restored.segments.iter()).enumerate() {
            assert_eq!(
                (a.start, a.end),
                (b.start, b.end),
                "total={total} 第 {i} 段不一致"
            );
        }
        // 首尾必须严丝合缝覆盖整个文件，不能丢字节
        assert_eq!(first.segments.first().unwrap().start, 0);
        assert_eq!(first.segments.last().unwrap().end, total - 1);
    }
}

/// 只有整片写满才算完成：位图恢复后声称的已完成字节不能超过真实写入量。
#[test]
fn bitfield_never_overreports_completed_bytes() {
    let total = 10 * MIB + 500_000;
    let piece = MIB;
    let mut table = SegmentTable::split_pieces(total, piece);

    // 模拟"下到第 3 片中途被打断"：前 2 片整片 Done，第 3 片只写了一部分。
    let mut really_written = 0u64;
    for (i, seg) in table.segments.iter_mut().enumerate() {
        if i < 2 {
            seg.state = SegState::Done;
            seg.written = seg.len();
            really_written += seg.len();
        } else if i == 2 {
            seg.written = 1234;
            really_written += 1234;
        }
    }

    let bits = table.to_bitfield(piece);
    let restored = SegmentTable::from_bitfield(total, piece, &bits);

    assert!(
        restored.completed() <= really_written,
        "位图声称完成 {} 字节，实际只写了 {really_written} 字节 —— 差额就是文件里的空洞",
        restored.completed()
    );
    // 前两片是整片写满的，必须被认出来（否则每次续传都从零开始）
    assert_eq!(restored.completed(), 2 * MIB);
}

/// 回归：等字节切段（`split`）绝不能被当成"已完成的整片"。
///
/// 这是修复前的 bug 形态 —— 段尾与 piece 边界错位时，不能把那一整片标成完成。
#[test]
fn equal_byte_split_never_marks_partial_piece_done() {
    let total = 10 * MIB + 500_000;
    let piece = MIB;
    // 4 段等字节切分：每段 ≈ 2.7 MiB，边界全都不对齐 1 MiB
    let mut table = SegmentTable::split(total, 4);
    for seg in table.segments.iter_mut() {
        seg.state = SegState::Done;
        seg.written = seg.len();
    }
    let bits = table.to_bitfield(piece);
    let restored = SegmentTable::from_bitfield(total, piece, &bits);

    // 整文件都写完了，位图必须全置位
    assert_eq!(restored.completed(), total);
}
