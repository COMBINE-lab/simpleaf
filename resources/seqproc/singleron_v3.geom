header {
  efgdl = 2,
  name = "Singleron GEXSCOPE V3",
}

resources { bc1, bc2, bc3 }

bc1 = map_with_mismatch(b[9], $bc1, self, 1)
#[hamming(1)] l1 = f[ACGATG]
bc2 = map_with_mismatch(b[9], $bc2, self, 1)
#[hamming(1)] l2 = f[CATAGT]
bc3 = map_with_mismatch(b[9], $bc3, self, 1)
umi = u[12]
cdna = r:

1{
  (<bc1><l1><bc2><l2><bc3>x[1]<umi>r:) |
  (x[1]<bc1><l1><bc2><l2><bc3>x[1]<umi>r:) |
  (x[2]<bc1><l1><bc2><l2><bc3>x[1]<umi>r:) |
  (x[3]<bc1><l1><bc2><l2><bc3>x[1]<umi>r:)
}
2{<cdna>}
-> 1{<bc1><bc2><bc3><umi>} 2{<cdna>}
