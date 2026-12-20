header {
  efgdl = 2,
  name = "Illumina Single Cell 3' / PIPseq v3-v4",
}

b1 = b[8]
b2 = b[6]
b3 = b[6]
b4 = b[8]
umi = u[12]
cdna = r:

1{
  (<b1>f[ATG]<b2>f[GAG]<b3>f[TCGAG]<b4><umi>r:) |
  (x[1]<b1>f[ATG]<b2>f[GAG]<b3>f[TCGAG]<b4><umi>r:) |
  (x[2]<b1>f[ATG]<b2>f[GAG]<b3>f[TCGAG]<b4><umi>r:) |
  (x[3]<b1>f[ATG]<b2>f[GAG]<b3>f[TCGAG]<b4><umi>r:)
}
2{<cdna>}
-> 1{<b1><b2><b3><b4><umi>} 2{<cdna>}
