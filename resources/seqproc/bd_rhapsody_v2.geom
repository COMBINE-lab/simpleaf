header {
  efgdl = 2,
  name = "BD Rhapsody (Enhanced V2/V3 beads)",
}

resources { cls1, cls2, cls3 }

cls1 = map_with_mismatch(b[9], $cls1, self, 1)
l1 = f[GTGA]
cls2 = map_with_mismatch(b[9], $cls2, self, 1)
l2 = f[GACA]
cls3 = map_with_mismatch(b[9], $cls3, self, 1)
umi = u[8]
cdna = r:

1{
  (<cls1><l1><cls2><l2><cls3><umi>r:) |
  (x[1]<cls1><l1><cls2><l2><cls3><umi>r:) |
  (x[2]<cls1><l1><cls2><l2><cls3><umi>r:) |
  (x[3]<cls1><l1><cls2><l2><cls3><umi>r:)
}
2{<cdna>}
-> 1{<cls1><cls2><cls3><umi>} 2{<cdna>}
