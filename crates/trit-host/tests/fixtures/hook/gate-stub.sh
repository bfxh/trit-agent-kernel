#!/usr/bin/env bash
# 钩子链接线夹具的「判定本体」桩：打印自己的身份，然后非 0 退出。
# 打印用来证明提交真的跑到了**当前 checkout** 的 scripts/pre-commit.sh；非 0 用来证明
# 判定文件的退出码真能把提交拦下来（拦不住的门只是多打一行字）。
# {marker} 由测试替换成 MAIN-GATE / WT-GATE，用来分辨跑的是哪一份门。
echo "gate-stub {marker}"
exit 7
