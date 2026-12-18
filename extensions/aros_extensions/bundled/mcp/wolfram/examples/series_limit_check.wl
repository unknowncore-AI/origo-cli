Clear[eps];
$Assumptions = eps > 0 && Element[eps, Reals];
Print["Assumptions: ", $Assumptions];
Print["Series[Log[1 + eps], {eps, 0, 4}]: ", Series[Log[1 + eps], {eps, 0, 4}]];
Print["Limit[Log[1 + eps]/eps, eps -> 0, Direction -> FromAbove]: ", Limit[Log[1 + eps]/eps, eps -> 0, Direction -> "FromAbove"]];
