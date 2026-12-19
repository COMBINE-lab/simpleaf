header {
  efgdl = 2,
  name = "MGI DNBelab C4 / C-series HT",
}

resources { bc }

bc1 = map_with_mismatch(b[10], $bc, self, 1)
bc2 = map_with_mismatch(b[10], $bc, self, 1)
umi = u[10]
cdna = r:

1{<bc1><bc2><umi>r:}
2{<cdna>}
-> 1{<bc1><bc2><umi>} 2{<cdna>}
