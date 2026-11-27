const NAV_GROUPS = [
  {
    label: "文件整理",
    items: [
      ["①", "文件分组"], ["②", "文件名添加路径"], ["③", "移动到根目录"],
      ["④", "删除空文件夹"], ["⑤", "实况图分组"], ["⑥", "序号重命名"], ["⑦", "文件名删除"],
    ],
  },
  {
    label: "媒体处理",
    items: [
      ["⑧", "视频常用压制"], ["⑨", "视频合并"], ["⑩", "视频横竖屏"],
      ["⑪", "音轨提取"], ["⑭", "视频字幕清理"],
    ],
  },
  {
    label: "图片",
    items: [["⑫", "WebP 转 JPG"], ["⑬", "图片压缩"]],
  },
  {
    label: "文本",
    items: [["⑮", "图片生成 MD"], ["⑯", "TXT 转图片"], ["⑰", "TXT 合并"], ["⑱", "TXT 重命名"]],
  },
  {
    label: "校验与备份",
    items: [["⑲", "加密包分类"], ["⑳", "ReSoBackup 备份"], ["㉑", "硬盘哈希扫描"], ["㉒", "Robocopy 极速复制"]],
  },
];

function renderNav(activeLabel) {
  let items = "";
  for (const group of NAV_GROUPS) {
    items += `<div class="nav-cat">${group.label}</div>`;
    for (const [num, name] of group.items) {
      const active = name === activeLabel ? " active" : "";
      items += `<div class="nav-item${active}"><span class="num">${num}</span><span>${name}</span></div>`;
    }
  }
  document.write(`
    <nav class="nav">
      <div class="brand">
        <div class="mark">文</div>
        <div class="brand-text">
          <div class="brand-name">文件工具箱</div>
          <div class="brand-sub">v2.12 · Rust / Slint</div>
        </div>
      </div>
      <div class="nav-scroll">${items}</div>
      <div class="nav-foot">
        <div class="nav-status"><span class="dot"></span>FFmpeg 就绪</div>
        <div class="nav-actions">
          <span title="设置">⚙</span>
          <span title="关于">?</span>
        </div>
      </div>
    </nav>
  `);
}
