#!/usr/bin/env node
// 给插件市场的 index.json 生成签名（index.json.sig）。
//
// 为什么需要：index.json 里写着"哪个 zip、sha256 是多少"，而 sha256 是索引
// 自己给的。谁改了索引就能指定任意 zip 并配上对应哈希，光比对哈希挡不住。
// 所以索引本身要用 ed25519 私钥签名，ADL 里内置对应的公钥
// （`crates/adl-gui/src/market.rs` 的 `INDEX_PUBKEY_B64`）做校验。
//
// 用法（私钥只放仓库外的受控目录，不要入库、不要外传）：
//   $env:ADL_INDEX_KEY = 'E:\secure\adl-index-priv.pem'
//   node scripts/sign-index.js <index.json>
// 或 node scripts/sign-index.js <index.json> <仓库外的私钥.pem>
//
// 不再默认读工作区里的 ./adl-index-priv.pem，避免密钥文件又被放回工程目录。
// 输出写到 <index.json>.sig（base64 单行，末尾带换行）。
//
// 🔴 签的是文件的**原始字节**，所以别在签名之后再跑格式化工具；
//    改了 index.json 必须重新签一次，否则用户那边会报"签名校验失败"。

const fs = require("fs");
const crypto = require("crypto");

function main() {
  const args = process.argv.slice(2);
  if (args.length < 1) {
    console.error("用法: node scripts/sign-index.js <index.json> [私钥.pem]");
    process.exit(2);
  }
  const indexPath = args[0];
  const keyPath = args[1] || process.env.ADL_INDEX_KEY || "";

  if (!fs.existsSync(indexPath)) {
    console.error("找不到索引文件: " + indexPath);
    process.exit(1);
  }
  if (!keyPath) {
    console.error("必须用第二个参数或 ADL_INDEX_KEY 指定仓库外的私钥路径（不能留空）");
    process.exit(2);
  }
  if (!fs.existsSync(keyPath)) {
    console.error("找不到私钥: " + keyPath);
    process.exit(1);
  }

  const text = fs.readFileSync(indexPath);
  const priv = crypto.createPrivateKey(fs.readFileSync(keyPath));
  const sig = crypto.sign(null, text, priv).toString("base64");

  const outPath = indexPath + ".sig";
  fs.writeFileSync(outPath, sig + "\n", { encoding: "utf8" });

  // 顺手核对一遍公钥，免得用错钥匙签完才发现。
  const pub = crypto.createPublicKey(priv);
  const raw = pub.export({ type: "spki", format: "der" }).subarray(-32);
  console.log("私钥对应公钥(base64): " + raw.toString("base64"));
  console.log("签名: " + outPath + " (" + sig.length + " 字符)");
  console.log("请确认上面的公钥与 market.rs 里的 INDEX_PUBKEY_B64 一致。");
}

main();
