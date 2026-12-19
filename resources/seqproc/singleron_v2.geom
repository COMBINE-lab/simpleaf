header {
  efgdl = 2,
  name = "Singleron GEXSCOPE V2",
}

resources { bc1, bc2, bc3 }

bc1 = map_with_mismatch(b[9], $bc1, self, 1)
bc2 = map_with_mismatch(b[9], $bc2, self, 1)
bc3 = map_with_mismatch(b[9], $bc3, self, 1)
umi = u[12]
cdna = r:

1{<bc1>(f[ATCCACGTGCTTGAGA]|f[TCGGTGACAGCCATAT]|f[CGAACATGTAGGTCTC]|f[GATTGTCACTAACGCG])<bc2>(f[TCAGCATGCGGCTACG]|f[CGTAGTCAGAAGCTGA]|f[GACTACGTATTAGCAT]|f[ATGCTGACTCCTAGTC])<bc3>x[1]<umi>r:}
2{<cdna>}
-> 1{<bc1><bc2><bc3><umi>} 2{<cdna>}
